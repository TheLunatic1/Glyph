use anyhow::{anyhow, Context, Result};
use axum::extract::{DefaultBodyLimit, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use directories::BaseDirs;
use glyph_core::agent_access::{
    load_agent_access_settings, load_or_init_agent_access_settings, save_agent_access_settings,
    AgentAccessMode, AgentAccessSettings,
};
use glyph_core::containers::{ContainerAction, ContainerDetails};
use glyph_core::crypto::write_restricted_file;
use glyph_core::models::{
    CommandSnippet, ConnectionConfig, IdentitySummary, KnownHostEntry, SnippetPackage,
    SshKeySummary, TelemetrySnapshot,
};
use glyph_core::sftp::{sftp_transfer_between_sessions, SftpEntry};
use glyph_core::ssh::{
    ConnectOutcome, ExecError, ExecOptions, ExecOutput, HostKeyPrompt, SessionEvent, SshSession,
};
use glyph_core::telemetry::{telemetry_unsupported, TelemetryTracker};
use glyph_core::tunnels::TunnelInfo;
use glyph_core::vault::VaultManager;
use hmac::{Hmac, KeyInit, Mac};
use rand::rngs::SysRng;
use rand::TryRng;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::Sha256;
use std::collections::HashMap;
use std::future::Future;
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex, RwLock as StdRwLock};
use std::time::{Duration, Instant, SystemTime};
use tokio::net::TcpListener;
use tokio::sync::{mpsc, oneshot, Mutex, Semaphore};
use tokio::task::{JoinHandle, JoinSet};
use tokio_util::sync::CancellationToken;

static XFER_SEQ: AtomicU64 = AtomicU64::new(1);

pub const DEFAULT_API_PORT: u16 = 15354;

/// Time limit for an agent command when the caller does not give `timeoutSeconds`.
pub const DEFAULT_AGENT_EXEC_TIMEOUT_SECS: u64 = 120;
/// Largest `timeoutSeconds` a caller may ask for.
pub const MAX_AGENT_EXEC_TIMEOUT_SECS: u64 = 1800;
/// Cap on the stdout + stderr captured for one agent command. The command is stopped
/// when it is reached.
pub const AGENT_EXEC_MAX_OUTPUT_BYTES: usize = 1024 * 1024;
/// Largest request body a route accepts (this bounds `content` of a file write).
pub const MAX_REQUEST_BODY_BYTES: usize = 2 * 1024 * 1024;
/// How many hosts of a group run a broadcast command at the same time.
const GROUP_EXEC_PARALLELISM: usize = 8;
/// Added to each host's command limit in a group command, to allow for connecting.
const GROUP_EXEC_CONNECT_ALLOWANCE: Duration = Duration::from_secs(60);
/// Longest a whole group command may run. A group whose hosts, run in batches of
/// `GROUP_EXEC_PARALLELISM`, could need longer at the requested limit is refused up
/// front rather than cut off partway. `glyph-mcp` waits this long plus a margin.
pub const GROUP_EXEC_MAX_TOTAL_SECS: u64 = 2 * 3600;
const GROUP_EXEC_MAX_TOTAL: Duration = Duration::from_secs(GROUP_EXEC_MAX_TOTAL_SECS);

/// How long a group command on `hosts` hosts may take when each host gets `timeout`
/// plus the connect allowance and at most `GROUP_EXEC_PARALLELISM` run at once.
/// `None` when that exceeds [`GROUP_EXEC_MAX_TOTAL_SECS`].
fn group_exec_overall_limit(hosts: usize, timeout: Duration) -> Option<Duration> {
    let batches = u32::try_from(hosts.div_ceil(GROUP_EXEC_PARALLELISM)).ok()?;
    let total = (timeout + GROUP_EXEC_CONNECT_ALLOWANCE).checked_mul(batches)?;
    (total <= GROUP_EXEC_MAX_TOTAL).then_some(total)
}

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// What an API-initiated connection does with a host key Glyph has not seen before.
/// A key that differs from the saved one is refused under both policies.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApiHostKeyPolicy {
    AutoTrustFirstUse,
    StrictKnownHosts,
}

/// Decides, for every request, whether the API answers at all: the desktop app's lock
/// state and the persisted [`AgentAccessSettings`]. Cheap to clone; all clones share
/// one state.
#[derive(Clone)]
pub struct ApiAccessControl {
    inner: Arc<AccessInner>,
}

struct AccessInner {
    locked: AtomicBool,
    state: StdRwLock<AccessState>,
}

struct AccessState {
    settings: AgentAccessSettings,
    /// Set when the settings file exists but cannot be used. Access is refused while
    /// it is set.
    invalid: Option<String>,
    file: Option<WatchedSettingsFile>,
}

struct WatchedSettingsFile {
    path: PathBuf,
    stamp: Option<(SystemTime, u64)>,
    last_check: Instant,
}

/// How often the settings file is checked for an edit made outside this process.
const SETTINGS_RECHECK_INTERVAL: Duration = Duration::from_secs(1);

fn file_stamp(path: &Path) -> Option<(SystemTime, u64)> {
    let meta = std::fs::metadata(path).ok()?;
    Some((meta.modified().ok()?, meta.len()))
}

impl ApiAccessControl {
    /// In-memory settings, unlocked. For tests and embedders without a settings file.
    pub fn new(settings: AgentAccessSettings) -> Self {
        Self {
            inner: Arc::new(AccessInner {
                locked: AtomicBool::new(false),
                state: StdRwLock::new(AccessState {
                    settings,
                    invalid: None,
                    file: None,
                }),
            }),
        }
    }

    /// Settings backed by `path`. The file is created on first use (see
    /// [`load_or_init_agent_access_settings`] for what `existing_install` decides) and
    /// re-read when it changes on disk, so an edit takes effect without a restart. If
    /// the file cannot be read or parsed, every request is refused until it is fixed.
    pub fn from_settings_file(path: PathBuf, existing_install: bool) -> Self {
        let (settings, invalid) = match load_or_init_agent_access_settings(&path, existing_install)
        {
            Ok(s) => (s, None),
            Err(e) => {
                log::warn!("Agent access settings unusable, refusing agent access: {e:#}");
                (
                    AgentAccessSettings {
                        mode: AgentAccessMode::Off,
                        ..AgentAccessSettings::default()
                    },
                    Some(format!("{e:#}")),
                )
            }
        };
        let stamp = file_stamp(&path);
        Self {
            inner: Arc::new(AccessInner {
                locked: AtomicBool::new(false),
                state: StdRwLock::new(AccessState {
                    settings,
                    invalid,
                    file: Some(WatchedSettingsFile {
                        path,
                        stamp,
                        last_check: Instant::now(),
                    }),
                }),
            }),
        }
    }

    /// Mirror of the desktop app lock. While `true` every request gets `423 Locked`.
    pub fn set_locked(&self, locked: bool) {
        self.inner.locked.store(locked, Ordering::SeqCst);
    }

    pub fn is_locked(&self) -> bool {
        self.inner.locked.load(Ordering::SeqCst)
    }

    /// Current settings, after picking up any change to the settings file.
    pub fn settings(&self) -> AgentAccessSettings {
        self.current().0
    }

    /// Why access is being refused because of a broken settings file, if it is.
    pub fn settings_error(&self) -> Option<String> {
        self.current().1
    }

    pub fn settings_path(&self) -> Option<PathBuf> {
        let state = self.inner.state.read().unwrap_or_else(|p| p.into_inner());
        state.file.as_ref().map(|f| f.path.clone())
    }

    /// Replace the settings and, when backed by a file, save them. On a save error
    /// the settings in effect are left unchanged.
    pub fn update_settings(&self, settings: AgentAccessSettings) -> Result<()> {
        let mut state = self.inner.state.write().unwrap_or_else(|p| p.into_inner());
        if let Some(file) = &mut state.file {
            save_agent_access_settings(&file.path, &settings)?;
            file.stamp = file_stamp(&file.path);
            file.last_check = Instant::now();
        }
        state.settings = settings;
        state.invalid = None;
        Ok(())
    }

    pub fn host_key_policy(&self) -> ApiHostKeyPolicy {
        if self.settings().auto_trust_new_host_keys {
            ApiHostKeyPolicy::AutoTrustFirstUse
        } else {
            ApiHostKeyPolicy::StrictKnownHosts
        }
    }

    fn current(&self) -> (AgentAccessSettings, Option<String>) {
        {
            let state = self.inner.state.read().unwrap_or_else(|p| p.into_inner());
            let due = state
                .file
                .as_ref()
                .is_some_and(|f| f.last_check.elapsed() >= SETTINGS_RECHECK_INTERVAL);
            if !due {
                return (state.settings.clone(), state.invalid.clone());
            }
        }
        let mut state = self.inner.state.write().unwrap_or_else(|p| p.into_inner());
        self.reload_if_changed(&mut state);
        (state.settings.clone(), state.invalid.clone())
    }

    fn reload_if_changed(&self, state: &mut AccessState) {
        let Some(file) = &mut state.file else { return };
        file.last_check = Instant::now();
        let stamp = file_stamp(&file.path);
        if stamp == file.stamp {
            return;
        }
        file.stamp = stamp;
        match load_agent_access_settings(&file.path) {
            Ok(Some(settings)) => {
                if settings != state.settings || state.invalid.is_some() {
                    log::info!(
                        "Agent access settings reloaded: mode {}",
                        settings.mode.as_str()
                    );
                }
                state.settings = settings;
                state.invalid = None;
            }
            // Deleting a working file must not widen access; put the current settings
            // back. Deleting a broken file starts again at the default (read-only), the
            // same as a restart would; the upgrade grant is never given again.
            Ok(None) => {
                let replacement = if state.invalid.is_none() {
                    state.settings.clone()
                } else {
                    AgentAccessSettings::default()
                };
                match save_agent_access_settings(&file.path, &replacement) {
                    Ok(()) => {
                        if state.invalid.is_some() {
                            log::info!(
                                "Broken agent access settings file removed; recreated as {}",
                                replacement.mode.as_str()
                            );
                        }
                        state.settings = replacement;
                        state.invalid = None;
                    }
                    Err(e) => log::warn!("Could not rewrite agent access settings: {e:#}"),
                }
                file.stamp = file_stamp(&file.path);
            }
            Err(e) => {
                log::warn!("Agent access settings unusable, refusing agent access: {e:#}");
                state.invalid = Some(format!("{e:#}"));
            }
        }
    }

    /// The refusal that applies to every route right now, if any.
    fn blanket_refusal(&self) -> Option<ApiError> {
        if self.is_locked() {
            return Some(ApiError::locked());
        }
        let (settings, invalid) = self.current();
        if let Some(reason) = invalid {
            return Some(ApiError::forbidden(
                "agent_access_settings_invalid",
                format!(
                    "Agent access is refused because its settings file cannot be used: {reason}. \
                     Fix the file, delete it to start again at read-only, or choose an \
                     access level in Glyph's settings."
                ),
            ));
        }
        if settings.mode == AgentAccessMode::Off {
            return Some(ApiError::forbidden(
                "agent_access_off",
                "Agent access is switched off in Glyph. The owner can turn it on under \
                 Settings > AI Agents (MCP), or by setting \"mode\" in agent_access.json.",
            ));
        }
        None
    }

    /// The refusal that applies to routes that change something, if any.
    fn write_refusal(&self) -> Option<ApiError> {
        if self.settings().mode == AgentAccessMode::Full {
            return None;
        }
        Some(ApiError::forbidden(
            "read_only",
            "Glyph agent access is read-only: listing, reading files and statistics are \
             allowed, but this action runs a command or changes something and is refused. \
             Only the owner can switch to full access, in Glyph's settings.",
        ))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApiUiTab {
    Dashboard,
    Terminal,
    Sftp,
    Commands,
    Secrets,
    Tunnels,
    Containers,
    Vnc,
}

#[derive(Clone)]
pub enum ApiUiEvent {
    SessionConnected {
        server_id: String,
        server_name: String,
        os: Option<String>,
        session: SshSession,
    },
    SessionDisconnected {
        server_id: String,
    },
    SwitchTab {
        server_id: String,
        tab: ApiUiTab,
    },
    SecretsChanged {
        server_id: String,
    },
    CommandsChanged {
        server_id: String,
    },
    TunnelsChanged {
        server_id: String,
    },
    VaultChanged,
    AgentCommandStarted {
        server_id: String,
        command: String,
    },
    AgentCommandOutput {
        server_id: String,
        output: String,
    },
    AgentTelemetryUpdated {
        server_id: String,
        snapshot: Box<TelemetrySnapshot>,
    },
    AgentSftpFile {
        server_id: String,
        action: String,
        path: String,
        content: String,
    },
    AgentSftpDir {
        server_id: String,
        path: String,
        entries: Vec<SftpEntry>,
        status: String,
    },
    AgentSftpRefresh {
        server_id: String,
        dir: String,
        status: String,
    },
    AgentTunnelDirection {
        server_id: String,
        direction: String,
    },
    AgentContainerDetail {
        server_id: String,
        container_id: String,
        show_inspect: bool,
        logs: Option<String>,
        inspect: Option<Box<ContainerDetails>>,
    },
    AgentComposeResult {
        server_id: String,
        dir: String,
        output: String,
    },
    AgentOpenVnc {
        server_id: String,
        host: String,
        port: u16,
        auto_connect: bool,
    },
}

impl std::fmt::Debug for ApiUiEvent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::SessionConnected {
                server_id,
                server_name,
                os,
                ..
            } => f
                .debug_struct("SessionConnected")
                .field("server_id", server_id)
                .field("server_name", server_name)
                .field("os", os)
                .finish(),
            Self::SessionDisconnected { server_id } => f
                .debug_struct("SessionDisconnected")
                .field("server_id", server_id)
                .finish(),
            Self::SwitchTab { server_id, tab } => f
                .debug_struct("SwitchTab")
                .field("server_id", server_id)
                .field("tab", tab)
                .finish(),
            Self::SecretsChanged { server_id } => f
                .debug_struct("SecretsChanged")
                .field("server_id", server_id)
                .finish(),
            Self::CommandsChanged { server_id } => f
                .debug_struct("CommandsChanged")
                .field("server_id", server_id)
                .finish(),
            Self::TunnelsChanged { server_id } => f
                .debug_struct("TunnelsChanged")
                .field("server_id", server_id)
                .finish(),
            Self::VaultChanged => f.write_str("VaultChanged"),
            Self::AgentCommandStarted { server_id, command } => f
                .debug_struct("AgentCommandStarted")
                .field("server_id", server_id)
                .field("command", command)
                .finish(),
            Self::AgentCommandOutput { server_id, output } => f
                .debug_struct("AgentCommandOutput")
                .field("server_id", server_id)
                .field("output_len", &output.len())
                .finish(),
            Self::AgentTelemetryUpdated {
                server_id,
                snapshot,
            } => f
                .debug_struct("AgentTelemetryUpdated")
                .field("server_id", server_id)
                .field("cpu_pct", &snapshot.cpu_pct)
                .finish(),
            Self::AgentSftpFile {
                server_id,
                action,
                path,
                ..
            } => f
                .debug_struct("AgentSftpFile")
                .field("server_id", server_id)
                .field("action", action)
                .field("path", path)
                .finish(),
            Self::AgentSftpDir {
                server_id,
                path,
                entries,
                ..
            } => f
                .debug_struct("AgentSftpDir")
                .field("server_id", server_id)
                .field("path", path)
                .field("entries_len", &entries.len())
                .finish(),
            Self::AgentSftpRefresh {
                server_id,
                dir,
                status,
            } => f
                .debug_struct("AgentSftpRefresh")
                .field("server_id", server_id)
                .field("dir", dir)
                .field("status", status)
                .finish(),
            Self::AgentTunnelDirection {
                server_id,
                direction,
            } => f
                .debug_struct("AgentTunnelDirection")
                .field("server_id", server_id)
                .field("direction", direction)
                .finish(),
            Self::AgentContainerDetail {
                server_id,
                container_id,
                show_inspect,
                ..
            } => f
                .debug_struct("AgentContainerDetail")
                .field("server_id", server_id)
                .field("container_id", container_id)
                .field("show_inspect", show_inspect)
                .finish(),
            Self::AgentComposeResult {
                server_id,
                dir,
                output,
            } => f
                .debug_struct("AgentComposeResult")
                .field("server_id", server_id)
                .field("dir", dir)
                .field("output_len", &output.len())
                .finish(),
            Self::AgentOpenVnc {
                server_id,
                host,
                port,
                auto_connect,
            } => f
                .debug_struct("AgentOpenVnc")
                .field("server_id", server_id)
                .field("host", host)
                .field("port", port)
                .field("auto_connect", auto_connect)
                .finish(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ApiServerSummary {
    pub id: String,
    pub name: String,
    pub host: String,
    pub username: String,
    pub port: u16,
    pub os: Option<String>,
    pub group_id: Option<String>,
    pub tags: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ApiSecretSummary {
    pub id: String,
    pub name: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ApiGroupSummary {
    pub id: String,
    pub name: String,
    pub parent_id: Option<String>,
    pub tags: Vec<String>,
    pub server_ids: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct GroupCommandResult {
    pub server_id: String,
    pub server_name: String,
    /// `true` only when the command ran to completion and exited with status 0.
    pub ok: bool,
    pub output: Option<String>,
    pub error: Option<String>,
    #[serde(default)]
    pub stderr: Option<String>,
    #[serde(default)]
    pub exit_code: Option<u32>,
    #[serde(default)]
    pub timed_out: bool,
    #[serde(default)]
    pub truncated: bool,
}

/// Outcome of one agent command. A command that exits non-zero or hits its time limit
/// is still a result, not an API error, so the caller gets whatever it printed.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ApiExecResult {
    /// stdout followed by stderr, for callers that only want text.
    pub output: String,
    pub stdout: String,
    pub stderr: String,
    /// `None` when the command timed out, was stopped at the output cap, was killed by
    /// a signal, or the server reported no status.
    pub exit_code: Option<u32>,
    pub exit_signal: Option<String>,
    /// The output cap was reached and the command was stopped.
    pub truncated: bool,
    /// The time limit was reached and the command was stopped.
    pub timed_out: bool,
    pub timeout_seconds: u64,
}

impl ApiExecResult {
    fn from_output(out: ExecOutput, timed_out: bool, timeout: Duration) -> Self {
        let mut output = out.stdout.clone();
        if !out.stderr.is_empty() {
            if !output.is_empty() && !output.ends_with('\n') {
                output.push('\n');
            }
            output.push_str(&out.stderr);
        }
        Self {
            output,
            stdout: out.stdout,
            stderr: out.stderr,
            exit_code: out.exit_status,
            exit_signal: out.exit_signal,
            truncated: out.truncated,
            timed_out,
            timeout_seconds: timeout.as_secs(),
        }
    }

    pub fn succeeded(&self) -> bool {
        self.exit_code == Some(0) && !self.truncated && !self.timed_out
    }

    /// Short reason for a result that is not a success, `None` for a success.
    pub fn failure_reason(&self) -> Option<String> {
        if self.succeeded() {
            return None;
        }
        Some(if self.timed_out {
            format!(
                "timed out after {} s; the command was stopped",
                self.timeout_seconds
            )
        } else if self.truncated {
            format!(
                "output limit of {AGENT_EXEC_MAX_OUTPUT_BYTES} bytes reached; the command was stopped"
            )
        } else if let Some(sig) = &self.exit_signal {
            format!("killed by signal {sig}")
        } else {
            match self.exit_code {
                Some(code) => format!("exit status {code}"),
                None => "the server reported no exit status".to_string(),
            }
        })
    }
}

/// Validates a caller's `timeoutSeconds`.
pub fn resolve_agent_exec_timeout(timeout_secs: Option<u64>) -> ApiResult<Duration> {
    match timeout_secs {
        None => Ok(Duration::from_secs(DEFAULT_AGENT_EXEC_TIMEOUT_SECS)),
        Some(secs) if (1..=MAX_AGENT_EXEC_TIMEOUT_SECS).contains(&secs) => {
            Ok(Duration::from_secs(secs))
        }
        Some(secs) => Err(ApiError::bad_request(format!(
            "timeoutSeconds must be between 1 and {MAX_AGENT_EXEC_TIMEOUT_SECS} (got {secs}); \
             the default is {DEFAULT_AGENT_EXEC_TIMEOUT_SECS}"
        ))),
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SnippetInput {
    pub name: String,
    pub cmd: String,
}

#[derive(Debug, Clone)]
pub struct ApiError {
    pub status: StatusCode,
    pub message: String,
    /// Stable machine-readable reason, sent as `"code"` next to `"error"`. Set for
    /// refusals a caller may want to tell apart (`locked`, `read_only`, ...).
    pub code: Option<&'static str>,
}

impl ApiError {
    pub fn bad_request(msg: impl Into<String>) -> Self {
        Self {
            status: StatusCode::BAD_REQUEST,
            message: msg.into(),
            code: None,
        }
    }

    pub fn not_found(msg: impl Into<String>) -> Self {
        Self {
            status: StatusCode::NOT_FOUND,
            message: msg.into(),
            code: None,
        }
    }

    pub fn internal(msg: impl Into<String>) -> Self {
        Self {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            message: msg.into(),
            code: None,
        }
    }

    /// `403 Forbidden` with a reason code.
    pub fn forbidden(code: &'static str, msg: impl Into<String>) -> Self {
        Self {
            status: StatusCode::FORBIDDEN,
            message: msg.into(),
            code: Some(code),
        }
    }

    /// `423 Locked`: the desktop app lock is engaged.
    pub fn locked() -> Self {
        Self {
            status: StatusCode::LOCKED,
            message: "Glyph is locked. Unlock the Glyph desktop app to let agents continue."
                .to_string(),
            code: Some("locked"),
        }
    }

    pub fn timeout(msg: impl Into<String>) -> Self {
        Self {
            status: StatusCode::GATEWAY_TIMEOUT,
            message: msg.into(),
            code: Some("timeout"),
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let body = match self.code {
            Some(code) => json!({ "error": self.message, "code": code }),
            None => json!({ "error": self.message }),
        };
        (self.status, Json(body)).into_response()
    }
}

pub type ApiResult<T> = std::result::Result<T, ApiError>;

pub trait ApiController: Send + Sync {
    fn list_servers(&self) -> BoxFuture<'_, ApiResult<Vec<ApiServerSummary>>>;
    fn connect(&self, server_id: String) -> BoxFuture<'_, ApiResult<()>>;
    fn disconnect(&self, server_id: String) -> BoxFuture<'_, ApiResult<()>>;
    /// `timeout_secs` is the caller's `timeoutSeconds`; see
    /// [`resolve_agent_exec_timeout`] for the default and the ceiling.
    fn execute(
        &self,
        server_id: String,
        command: String,
        timeout_secs: Option<u64>,
    ) -> BoxFuture<'_, ApiResult<ApiExecResult>>;
    fn telemetry(&self, server_id: String) -> BoxFuture<'_, ApiResult<TelemetrySnapshot>>;
    fn sftp_read(&self, server_id: String, path: String) -> BoxFuture<'_, ApiResult<String>>;
    fn sftp_write(
        &self,
        server_id: String,
        path: String,
        content: String,
    ) -> BoxFuture<'_, ApiResult<()>>;
    fn sftp_list(
        &self,
        server_id: String,
        path: String,
    ) -> BoxFuture<'_, ApiResult<Vec<SftpEntry>>>;
    fn sftp_mkdir(&self, server_id: String, path: String) -> BoxFuture<'_, ApiResult<()>>;
    fn sftp_rename(
        &self,
        server_id: String,
        old_path: String,
        new_path: String,
    ) -> BoxFuture<'_, ApiResult<()>>;
    fn sftp_chmod(
        &self,
        server_id: String,
        path: String,
        mode: u32,
    ) -> BoxFuture<'_, ApiResult<()>>;
    /// A directory is removed only if it is empty unless `recursive` is set.
    fn sftp_delete(
        &self,
        server_id: String,
        path: String,
        is_dir: bool,
        recursive: bool,
    ) -> BoxFuture<'_, ApiResult<()>>;
    fn sftp_transfer(
        &self,
        source_server_id: String,
        source_path: String,
        dest_server_id: String,
        dest_path: String,
    ) -> BoxFuture<'_, ApiResult<u64>>;
    fn tunnels_list(&self, server_id: String) -> BoxFuture<'_, ApiResult<Vec<TunnelInfo>>>;
    fn tunnels_start(
        &self,
        server_id: String,
        local_port: u16,
        remote_host: String,
        remote_port: u16,
        protocol: String,
    ) -> BoxFuture<'_, ApiResult<TunnelInfo>>;
    fn tunnels_start_remote(
        &self,
        server_id: String,
        remote_bind_addr: String,
        remote_port: u16,
        local_host: String,
        local_port: u16,
    ) -> BoxFuture<'_, ApiResult<TunnelInfo>>;
    fn tunnels_start_socks(
        &self,
        server_id: String,
        local_port: u16,
    ) -> BoxFuture<'_, ApiResult<TunnelInfo>>;
    fn tunnels_stop(
        &self,
        server_id: String,
        local_port: u16,
        tunnel_id: Option<String>,
    ) -> BoxFuture<'_, ApiResult<()>>;
    fn secrets_list(&self, server_id: String) -> BoxFuture<'_, ApiResult<Vec<ApiSecretSummary>>>;
    fn secrets_add(
        &self,
        server_id: String,
        name: String,
        value: String,
    ) -> BoxFuture<'_, ApiResult<String>>;
    fn containers_list(&self, server_id: String) -> BoxFuture<'_, ApiResult<String>>;
    fn containers_logs(
        &self,
        server_id: String,
        container_id: String,
        tail: u32,
    ) -> BoxFuture<'_, ApiResult<String>>;
    fn containers_inspect(
        &self,
        server_id: String,
        container_id: String,
        is_running: bool,
    ) -> BoxFuture<'_, ApiResult<ContainerDetails>>;
    fn containers_action(
        &self,
        server_id: String,
        container_id: String,
        action: String,
    ) -> BoxFuture<'_, ApiResult<()>>;
    fn containers_compose(
        &self,
        server_id: String,
        dir: String,
        action: String,
    ) -> BoxFuture<'_, ApiResult<String>>;
    fn commands_list(&self, server_id: String) -> BoxFuture<'_, ApiResult<Vec<CommandSnippet>>>;
    fn commands_add(
        &self,
        server_id: String,
        name: String,
        cmd: String,
    ) -> BoxFuture<'_, ApiResult<u64>>;
    fn commands_remove(&self, server_id: String, id: u64) -> BoxFuture<'_, ApiResult<()>>;
    fn groups_list(&self) -> BoxFuture<'_, ApiResult<Vec<ApiGroupSummary>>>;
    fn groups_execute(
        &self,
        group_id: String,
        command: String,
        timeout_secs: Option<u64>,
    ) -> BoxFuture<'_, ApiResult<Vec<GroupCommandResult>>>;
    fn snippet_packages_list(&self) -> BoxFuture<'_, ApiResult<Vec<SnippetPackage>>>;
    fn snippet_packages_add(
        &self,
        name: String,
        description: String,
        snippets: Vec<SnippetInput>,
    ) -> BoxFuture<'_, ApiResult<SnippetPackage>>;
    fn ssh_keys_list(&self) -> BoxFuture<'_, ApiResult<Vec<SshKeySummary>>>;
    fn identities_list(&self) -> BoxFuture<'_, ApiResult<Vec<IdentitySummary>>>;
    fn known_hosts_list(&self) -> BoxFuture<'_, ApiResult<Vec<KnownHostEntry>>>;
    fn vnc_open(
        &self,
        server_id: String,
        host: String,
        port: u16,
        auto_connect: bool,
    ) -> BoxFuture<'_, ApiResult<()>>;
}

pub fn default_mcp_token_path() -> Result<PathBuf> {
    if let Some(base) = BaseDirs::new() {
        return Ok(base.home_dir().join(".glyph").join("mcp_token"));
    }
    if let Ok(home) = std::env::var("HOME").or_else(|_| std::env::var("USERPROFILE")) {
        return Ok(PathBuf::from(home).join(".glyph").join("mcp_token"));
    }
    Err(anyhow!(
        "Unable to resolve user home directory for ~/.glyph/mcp_token"
    ))
}

/// Returns the token in `path`, creating one if there is none. The desktop app uses
/// [`start_local_api_with_rotated_token`] instead so that a leaked token stops working
/// at the next start.
pub fn ensure_mcp_token(path: &Path) -> Result<String> {
    if path.exists() {
        if let Ok(existing) = std::fs::read_to_string(path) {
            let trimmed = existing.trim().to_string();
            if trimmed.len() >= 32 {
                return Ok(trimmed);
            }
        }
    }
    rotate_mcp_token(path)
}

/// Writes a fresh random token to `path`, replacing any previous one, and returns it.
/// The file is replaced atomically and, on Unix, is created with mode 0600 every time;
/// a `.glyph` directory holding it is tightened to 0700. Clients must read the file for
/// each request instead of caching the token (`glyph-mcp` does).
pub fn rotate_mcp_token(path: &Path) -> Result<String> {
    let mut bytes = [0u8; 32];
    SysRng
        .try_fill_bytes(&mut bytes)
        .map_err(|e| anyhow!("OS RNG failure while creating MCP token: {e}"))?;
    let mut token = String::with_capacity(64);
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(&mut token, "{b:02x}");
    }

    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("Failed to create {}", parent.display()))?;
        restrict_glyph_dir(parent);
    }
    write_restricted_file(path, token.as_bytes())?;
    Ok(token)
}

/// Owner-only access for Glyph's own `~/.glyph` directory. Any other directory (a test
/// or a user override may point the token anywhere) is left as it is.
fn restrict_glyph_dir(dir: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if dir.file_name().and_then(|n| n.to_str()) == Some(".glyph") {
            if let Err(e) = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)) {
                log::warn!("Could not restrict {} to its owner: {e}", dir.display());
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = dir;
    }
}

/// Proof that the process answering on the API port knows the token, computed without
/// revealing it: `hex(HMAC-SHA256(token, "glyph-api-handshake-v1\n<nonce>\n<port>"))`.
/// `glyph-mcp` asks for it (`GET /api/handshake?nonce=...`) before it sends the token,
/// so a different program listening on the port does not receive it. The port is part
/// of the message so that such a program cannot obtain the proof from a real Glyph
/// listening elsewhere.
pub fn handshake_proof(token: &str, nonce: &str, port: u16) -> String {
    let mut mac = <Hmac<Sha256> as KeyInit>::new_from_slice(token.as_bytes())
        .expect("HMAC accepts keys of any length");
    mac.update(format!("glyph-api-handshake-v1\n{nonce}\n{port}").as_bytes());
    let mut hex = String::with_capacity(64);
    for b in mac.finalize().into_bytes() {
        use std::fmt::Write;
        let _ = write!(&mut hex, "{b:02x}");
    }
    hex
}

#[derive(Clone)]
struct AppState {
    token: Arc<String>,
    controller: Arc<dyn ApiController>,
    access: ApiAccessControl,
    port: u16,
}

pub struct LocalApiHandle {
    addr: SocketAddr,
    shutdown_tx: Option<oneshot::Sender<()>>,
    task: JoinHandle<()>,
}

impl LocalApiHandle {
    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    pub async fn shutdown(mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
        let _ = self.task.await;
    }
}

/// Routes that only list, read or measure. Allowed in read-only mode.
pub const READ_ROUTES: &[&str] = &[
    "/api/servers",
    "/api/connect",
    "/api/telemetry",
    "/api/sftp/read",
    "/api/sftp/list",
    "/api/tunnels/list",
    "/api/secrets/list",
    "/api/containers/list",
    "/api/containers/logs",
    "/api/containers/inspect",
    "/api/commands/list",
    "/api/groups",
    "/api/snippet_packages",
    "/api/ssh_keys",
    "/api/identities",
    "/api/known_hosts",
];

/// Routes that run a command, change files, containers, tunnels or saved data, or open
/// a new network path. Refused unless the access mode is `full`. Disconnecting is here
/// because it closes the server's windows, including sessions the user opened.
pub const WRITE_ROUTES: &[&str] = &[
    "/api/disconnect",
    "/api/execute",
    "/api/sftp/write",
    "/api/sftp/mkdir",
    "/api/sftp/rename",
    "/api/sftp/chmod",
    "/api/sftp/delete",
    "/api/sftp/transfer",
    "/api/tunnels/start",
    "/api/tunnels/start_remote",
    "/api/tunnels/start_socks",
    "/api/tunnels/stop",
    "/api/secrets/add",
    "/api/containers/action",
    "/api/containers/compose",
    "/api/commands/add",
    "/api/commands/remove",
    "/api/groups/execute",
    "/api/snippet_packages/add",
    "/api/vnc/open",
];

/// Starts the loopback API. `access` carries the app-lock state and the agent access
/// settings; every route checks it after the bearer token.
pub async fn start_local_api(
    bind_addr: SocketAddr,
    token: String,
    controller: Arc<dyn ApiController>,
    access: ApiAccessControl,
) -> Result<LocalApiHandle> {
    let listener = TcpListener::bind(bind_addr)
        .await
        .with_context(|| format!("Failed to bind Glyph Local API on {bind_addr}"))?;
    serve_local_api(listener, token, controller, access)
}

/// Like [`start_local_api`], but writes a fresh token to `token_path` for this run.
/// The token is rotated only after the port is bound, so a second Glyph process that
/// cannot bind does not invalidate the token of the one that is serving.
pub async fn start_local_api_with_rotated_token(
    bind_addr: SocketAddr,
    token_path: &Path,
    controller: Arc<dyn ApiController>,
    access: ApiAccessControl,
) -> Result<LocalApiHandle> {
    let listener = TcpListener::bind(bind_addr)
        .await
        .with_context(|| format!("Failed to bind Glyph Local API on {bind_addr}"))?;
    let token = rotate_mcp_token(token_path)?;
    serve_local_api(listener, token, controller, access)
}

fn serve_local_api(
    listener: TcpListener,
    token: String,
    controller: Arc<dyn ApiController>,
    access: ApiAccessControl,
) -> Result<LocalApiHandle> {
    let local_addr = listener.local_addr()?;

    let state = AppState {
        token: Arc::new(token),
        controller,
        access,
        port: local_addr.port(),
    };

    let read_routes = Router::new()
        .route("/api/servers", get(handle_list_servers))
        .route("/api/connect", post(handle_connect))
        .route("/api/telemetry", post(handle_telemetry))
        .route("/api/sftp/read", post(handle_sftp_read))
        .route("/api/sftp/list", post(handle_sftp_list))
        .route("/api/tunnels/list", post(handle_tunnels_list))
        .route("/api/secrets/list", post(handle_secrets_list))
        .route("/api/containers/list", post(handle_containers_list))
        .route("/api/containers/logs", post(handle_containers_logs))
        .route("/api/containers/inspect", post(handle_containers_inspect))
        .route("/api/commands/list", post(handle_commands_list))
        .route("/api/groups", get(handle_groups_list))
        .route("/api/snippet_packages", get(handle_snippet_packages_list))
        .route("/api/ssh_keys", get(handle_ssh_keys_list))
        .route("/api/identities", get(handle_identities_list))
        .route("/api/known_hosts", get(handle_known_hosts_list));

    let write_routes = Router::new()
        .route("/api/disconnect", post(handle_disconnect))
        .route("/api/execute", post(handle_execute))
        .route("/api/sftp/write", post(handle_sftp_write))
        .route("/api/sftp/mkdir", post(handle_sftp_mkdir))
        .route("/api/sftp/rename", post(handle_sftp_rename))
        .route("/api/sftp/chmod", post(handle_sftp_chmod))
        .route("/api/sftp/delete", post(handle_sftp_delete))
        .route("/api/sftp/transfer", post(handle_sftp_transfer))
        .route("/api/tunnels/start", post(handle_tunnels_start))
        .route(
            "/api/tunnels/start_remote",
            post(handle_tunnels_start_remote),
        )
        .route("/api/tunnels/start_socks", post(handle_tunnels_start_socks))
        .route("/api/tunnels/stop", post(handle_tunnels_stop))
        .route("/api/secrets/add", post(handle_secrets_add))
        .route("/api/containers/action", post(handle_containers_action))
        .route("/api/containers/compose", post(handle_containers_compose))
        .route("/api/commands/add", post(handle_commands_add))
        .route("/api/commands/remove", post(handle_commands_remove))
        .route("/api/groups/execute", post(handle_groups_execute))
        .route(
            "/api/snippet_packages/add",
            post(handle_snippet_packages_add),
        )
        .route("/api/vnc/open", post(handle_vnc_open))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            require_full_access,
        ));

    // Layers run outermost first: the last one added sees the request first. So the
    // order a request meets is: local-client check, bearer token, lock and access
    // mode, time limit, then (write routes only) the full-access check.
    let app = read_routes
        .merge(write_routes)
        .layer(middleware::from_fn(enforce_time_limit))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            require_access,
        ))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            require_bearer,
        ))
        // Answered without the token: it is how a client checks who is listening
        // before it sends the token.
        .route("/api/handshake", get(handle_handshake))
        .layer(middleware::from_fn(require_local_client))
        .layer(DefaultBodyLimit::max(MAX_REQUEST_BODY_BYTES))
        .with_state(state);

    let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
    let task = tokio::spawn(async move {
        let server = axum::serve(listener, app).with_graceful_shutdown(async {
            let _ = shutdown_rx.await;
        });
        if let Err(err) = server.await {
            log::error!("Glyph Local API server stopped with error: {err}");
        }
    });

    Ok(LocalApiHandle {
        addr: local_addr,
        shutdown_tx: Some(shutdown_tx),
        task,
    })
}

async fn require_bearer(
    State(state): State<AppState>,
    headers: HeaderMap,
    request: axum::extract::Request,
    next: Next,
) -> Response {
    let provided = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|raw| raw.strip_prefix("Bearer "))
        .unwrap_or("");

    if !constant_time_eq(provided.as_bytes(), state.token.as_bytes()) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({ "error": "Unauthorized" })),
        )
            .into_response();
    }

    next.run(request).await
}

/// App lock, broken settings and `off` mode: refuses every route.
async fn require_access(
    State(state): State<AppState>,
    request: axum::extract::Request,
    next: Next,
) -> Response {
    if let Some(refusal) = state.access.blanket_refusal() {
        return refusal.into_response();
    }
    next.run(request).await
}

/// Read-only mode: refuses the routes in [`WRITE_ROUTES`].
async fn require_full_access(
    State(state): State<AppState>,
    request: axum::extract::Request,
    next: Next,
) -> Response {
    if let Some(refusal) = state.access.write_refusal() {
        return refusal.into_response();
    }
    next.run(request).await
}

fn is_loopback_name(host: &str) -> bool {
    let h = host.trim().trim_start_matches('[').trim_end_matches(']');
    h.eq_ignore_ascii_case("localhost") || h.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

/// Host part of a `Host` header value such as `127.0.0.1:15354` or `[::1]:15354`.
fn host_header_name(value: &str) -> &str {
    let value = value.trim();
    if let Some(rest) = value.strip_prefix('[') {
        return rest.split(']').next().unwrap_or("");
    }
    value.rsplit_once(':').map_or(value, |(host, _)| host)
}

/// Defence in depth against web pages: a browser sends `Origin` on cross-site
/// requests, and a DNS-rebinding page arrives with its own name in `Host`. Neither
/// `glyph-mcp` nor a script talking to 127.0.0.1 does either. The token is still what
/// authenticates a request.
async fn require_local_client(
    headers: HeaderMap,
    request: axum::extract::Request,
    next: Next,
) -> Response {
    let host_ok = match headers.get(axum::http::header::HOST) {
        Some(v) => v
            .to_str()
            .is_ok_and(|s| is_loopback_name(host_header_name(s))),
        None => true,
    };
    if !host_ok || headers.contains_key(axum::http::header::ORIGIN) {
        return ApiError::forbidden(
            "not_local",
            "The Glyph local API only accepts requests addressed to 127.0.0.1 and not sent from a web page.",
        )
        .into_response();
    }
    next.run(request).await
}

/// Upper bound on how long a route may run, as a backstop behind the limits of the
/// individual operations. When it fires the handler is dropped, which stops a running
/// command.
fn route_time_limit(path: &str) -> Duration {
    Duration::from_secs(match path {
        "/api/execute" => MAX_AGENT_EXEC_TIMEOUT_SECS + 120,
        "/api/groups/execute" => GROUP_EXEC_MAX_TOTAL_SECS + 60,
        "/api/containers/compose" => 1800 + 60,
        "/api/sftp/delete" => 3600 + 60,
        "/api/sftp/transfer" => 4 * 3600,
        _ => 300,
    })
}

async fn enforce_time_limit(request: axum::extract::Request, next: Next) -> Response {
    let limit = route_time_limit(request.uri().path());
    match tokio::time::timeout(limit, next.run(request)).await {
        Ok(response) => response,
        Err(_) => ApiError::timeout(format!(
            "The request did not finish within {} s and was stopped",
            limit.as_secs()
        ))
        .into_response(),
    }
}

async fn handle_handshake(
    State(state): State<AppState>,
    Query(params): Query<HashMap<String, String>>,
) -> ApiResult<Json<Value>> {
    let nonce = params.get("nonce").map(String::as_str).unwrap_or("");
    if !(32..=128).contains(&nonce.len()) || !nonce.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(ApiError::bad_request(
            "nonce must be 32 to 128 hexadecimal characters",
        ));
    }
    Ok(Json(json!({
        "service": "glyph-local-api",
        "proof": handshake_proof(&state.token, nonce, state.port),
    })))
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    let max_len = a.len().max(b.len());
    let mut diff = a.len() ^ b.len();
    for i in 0..max_len {
        let x = a.get(i).copied().unwrap_or(0);
        let y = b.get(i).copied().unwrap_or(0);
        diff |= usize::from(x ^ y);
    }
    diff == 0 && !b.is_empty()
}

// ── Request Payloads ──────────────────────────────────────────────────────────

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ServerIdBody {
    server_id: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ExecuteBody {
    server_id: String,
    command: String,
    #[serde(default)]
    timeout_seconds: Option<u64>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SftpReadBody {
    server_id: String,
    path: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SftpWriteBody {
    server_id: String,
    path: String,
    content: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct TunnelsStartBody {
    server_id: String,
    #[serde(default)]
    local_port: u16,
    #[serde(default = "default_localhost")]
    remote_host: String,
    remote_port: u16,
    #[serde(default = "default_tcp")]
    protocol: String,
}

fn default_localhost() -> String {
    "127.0.0.1".to_string()
}

fn default_tcp() -> String {
    "TCP".to_string()
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct TunnelsStopBody {
    server_id: String,
    #[serde(default)]
    local_port: u16,
    #[serde(default)]
    tunnel_id: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct TunnelsStartRemoteBody {
    server_id: String,
    #[serde(default = "default_localhost")]
    remote_bind_addr: String,
    remote_port: u16,
    #[serde(default = "default_localhost")]
    local_host: String,
    local_port: u16,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct TunnelsStartSocksBody {
    server_id: String,
    #[serde(default)]
    local_port: u16,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SftpListBody {
    server_id: String,
    #[serde(default = "default_root")]
    path: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SftpPathBody {
    server_id: String,
    path: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SftpRenameBody {
    server_id: String,
    old_path: String,
    new_path: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SftpChmodBody {
    server_id: String,
    path: String,
    mode: Value,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SftpDeleteBody {
    server_id: String,
    path: String,
    #[serde(default)]
    is_dir: bool,
    #[serde(default)]
    recursive: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SftpTransferBody {
    source_server_id: String,
    source_path: String,
    dest_server_id: String,
    dest_path: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ContainersLogsBody {
    server_id: String,
    container_id: String,
    #[serde(default = "default_tail")]
    tail: u32,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ContainersInspectBody {
    server_id: String,
    container_id: String,
    #[serde(default = "default_true")]
    is_running: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ContainersActionBody {
    server_id: String,
    container_id: String,
    action: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ContainersComposeBody {
    server_id: String,
    dir: String,
    action: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GroupsExecuteBody {
    group_id: String,
    command: String,
    #[serde(default)]
    timeout_seconds: Option<u64>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SnippetPackagesAddBody {
    name: String,
    #[serde(default)]
    description: String,
    #[serde(default)]
    snippets: Vec<SnippetInput>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct VncOpenBody {
    server_id: String,
    #[serde(default = "default_localhost")]
    host: String,
    #[serde(default = "default_vnc_port")]
    port: u16,
    #[serde(default = "default_true")]
    auto_connect: bool,
}

fn default_root() -> String {
    "/".to_string()
}

fn default_tail() -> u32 {
    200
}

fn default_vnc_port() -> u16 {
    5900
}

fn default_true() -> bool {
    true
}

fn parse_chmod_mode(raw: &Value) -> ApiResult<u32> {
    let mode = match raw {
        Value::String(s) => {
            let cleaned = s.trim().trim_start_matches("0o").trim_start_matches("0O");
            if cleaned.is_empty() {
                return Err(ApiError::bad_request("mode cannot be empty"));
            }
            u32::from_str_radix(cleaned, 8)
                .map_err(|_| ApiError::bad_request(format!("Invalid octal mode \"{s}\"")))?
        }
        Value::Number(n) => {
            let v = n
                .as_u64()
                .ok_or_else(|| ApiError::bad_request("mode must be an octal string or integer"))?;
            u32::try_from(v).map_err(|_| ApiError::bad_request("mode out of range"))?
        }
        _ => {
            return Err(ApiError::bad_request(
                "mode must be an octal string (e.g. \"755\") or integer",
            ))
        }
    };
    if mode > 0o7777 {
        return Err(ApiError::bad_request("mode must be <= 07777"));
    }
    Ok(mode)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SecretsAddBody {
    server_id: String,
    name: String,
    value: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CommandsAddBody {
    server_id: String,
    name: String,
    cmd: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CommandsRemoveBody {
    server_id: String,
    id: u64,
}

// ── Route Handlers ────────────────────────────────────────────────────────────

async fn handle_list_servers(
    State(state): State<AppState>,
) -> ApiResult<Json<Vec<ApiServerSummary>>> {
    let list = state.controller.list_servers().await?;
    Ok(Json(list))
}

async fn handle_connect(
    State(state): State<AppState>,
    Json(body): Json<ServerIdBody>,
) -> ApiResult<Json<Value>> {
    state.controller.connect(body.server_id).await?;
    Ok(Json(json!({ "success": true })))
}

async fn handle_execute(
    State(state): State<AppState>,
    Json(body): Json<ExecuteBody>,
) -> ApiResult<Json<ApiExecResult>> {
    let result = state
        .controller
        .execute(body.server_id, body.command, body.timeout_seconds)
        .await?;
    Ok(Json(result))
}

async fn handle_sftp_read(
    State(state): State<AppState>,
    Json(body): Json<SftpReadBody>,
) -> ApiResult<Json<Value>> {
    let content = state
        .controller
        .sftp_read(body.server_id, body.path)
        .await?;
    Ok(Json(json!({ "content": content })))
}

async fn handle_sftp_write(
    State(state): State<AppState>,
    Json(body): Json<SftpWriteBody>,
) -> ApiResult<Json<Value>> {
    state
        .controller
        .sftp_write(body.server_id, body.path, body.content)
        .await?;
    Ok(Json(json!({ "success": true })))
}

async fn handle_tunnels_start(
    State(state): State<AppState>,
    Json(body): Json<TunnelsStartBody>,
) -> ApiResult<Json<TunnelInfo>> {
    let info = state
        .controller
        .tunnels_start(
            body.server_id,
            body.local_port,
            body.remote_host,
            body.remote_port,
            body.protocol,
        )
        .await?;
    Ok(Json(info))
}

async fn handle_tunnels_stop(
    State(state): State<AppState>,
    Json(body): Json<TunnelsStopBody>,
) -> ApiResult<Json<Value>> {
    state
        .controller
        .tunnels_stop(body.server_id, body.local_port, body.tunnel_id)
        .await?;
    Ok(Json(json!({ "success": true })))
}

async fn handle_disconnect(
    State(state): State<AppState>,
    Json(body): Json<ServerIdBody>,
) -> ApiResult<Json<Value>> {
    state.controller.disconnect(body.server_id).await?;
    Ok(Json(json!({ "success": true })))
}

async fn handle_telemetry(
    State(state): State<AppState>,
    Json(body): Json<ServerIdBody>,
) -> ApiResult<Json<TelemetrySnapshot>> {
    let snap = state.controller.telemetry(body.server_id).await?;
    Ok(Json(snap))
}

async fn handle_sftp_list(
    State(state): State<AppState>,
    Json(body): Json<SftpListBody>,
) -> ApiResult<Json<Vec<SftpEntry>>> {
    let entries = state
        .controller
        .sftp_list(body.server_id, body.path)
        .await?;
    Ok(Json(entries))
}

async fn handle_sftp_mkdir(
    State(state): State<AppState>,
    Json(body): Json<SftpPathBody>,
) -> ApiResult<Json<Value>> {
    state
        .controller
        .sftp_mkdir(body.server_id, body.path)
        .await?;
    Ok(Json(json!({ "success": true })))
}

async fn handle_sftp_rename(
    State(state): State<AppState>,
    Json(body): Json<SftpRenameBody>,
) -> ApiResult<Json<Value>> {
    state
        .controller
        .sftp_rename(body.server_id, body.old_path, body.new_path)
        .await?;
    Ok(Json(json!({ "success": true })))
}

async fn handle_sftp_chmod(
    State(state): State<AppState>,
    Json(body): Json<SftpChmodBody>,
) -> ApiResult<Json<Value>> {
    let mode = parse_chmod_mode(&body.mode)?;
    state
        .controller
        .sftp_chmod(body.server_id, body.path, mode)
        .await?;
    Ok(Json(
        json!({ "success": true, "mode": format!("{mode:04o}") }),
    ))
}

async fn handle_sftp_delete(
    State(state): State<AppState>,
    Json(body): Json<SftpDeleteBody>,
) -> ApiResult<Json<Value>> {
    state
        .controller
        .sftp_delete(body.server_id, body.path, body.is_dir, body.recursive)
        .await?;
    Ok(Json(json!({ "success": true })))
}

async fn handle_sftp_transfer(
    State(state): State<AppState>,
    Json(body): Json<SftpTransferBody>,
) -> ApiResult<Json<Value>> {
    let bytes = state
        .controller
        .sftp_transfer(
            body.source_server_id,
            body.source_path,
            body.dest_server_id,
            body.dest_path,
        )
        .await?;
    Ok(Json(json!({ "success": true, "bytesTransferred": bytes })))
}

async fn handle_tunnels_list(
    State(state): State<AppState>,
    Json(body): Json<ServerIdBody>,
) -> ApiResult<Json<Vec<TunnelInfo>>> {
    let list = state.controller.tunnels_list(body.server_id).await?;
    Ok(Json(list))
}

async fn handle_tunnels_start_remote(
    State(state): State<AppState>,
    Json(body): Json<TunnelsStartRemoteBody>,
) -> ApiResult<Json<TunnelInfo>> {
    let info = state
        .controller
        .tunnels_start_remote(
            body.server_id,
            body.remote_bind_addr,
            body.remote_port,
            body.local_host,
            body.local_port,
        )
        .await?;
    Ok(Json(info))
}

async fn handle_tunnels_start_socks(
    State(state): State<AppState>,
    Json(body): Json<TunnelsStartSocksBody>,
) -> ApiResult<Json<TunnelInfo>> {
    let info = state
        .controller
        .tunnels_start_socks(body.server_id, body.local_port)
        .await?;
    Ok(Json(info))
}

async fn handle_containers_logs(
    State(state): State<AppState>,
    Json(body): Json<ContainersLogsBody>,
) -> ApiResult<Json<Value>> {
    let logs = state
        .controller
        .containers_logs(body.server_id, body.container_id, body.tail)
        .await?;
    Ok(Json(json!({ "logs": logs })))
}

async fn handle_containers_inspect(
    State(state): State<AppState>,
    Json(body): Json<ContainersInspectBody>,
) -> ApiResult<Json<ContainerDetails>> {
    let details = state
        .controller
        .containers_inspect(body.server_id, body.container_id, body.is_running)
        .await?;
    Ok(Json(details))
}

async fn handle_containers_action(
    State(state): State<AppState>,
    Json(body): Json<ContainersActionBody>,
) -> ApiResult<Json<Value>> {
    state
        .controller
        .containers_action(body.server_id, body.container_id, body.action)
        .await?;
    Ok(Json(json!({ "success": true })))
}

async fn handle_containers_compose(
    State(state): State<AppState>,
    Json(body): Json<ContainersComposeBody>,
) -> ApiResult<Json<Value>> {
    let output = state
        .controller
        .containers_compose(body.server_id, body.dir, body.action)
        .await?;
    Ok(Json(json!({ "output": output })))
}

async fn handle_groups_list(
    State(state): State<AppState>,
) -> ApiResult<Json<Vec<ApiGroupSummary>>> {
    let groups = state.controller.groups_list().await?;
    Ok(Json(groups))
}

async fn handle_groups_execute(
    State(state): State<AppState>,
    Json(body): Json<GroupsExecuteBody>,
) -> ApiResult<Json<Vec<GroupCommandResult>>> {
    let results = state
        .controller
        .groups_execute(body.group_id, body.command, body.timeout_seconds)
        .await?;
    Ok(Json(results))
}

async fn handle_snippet_packages_list(
    State(state): State<AppState>,
) -> ApiResult<Json<Vec<SnippetPackage>>> {
    let pkgs = state.controller.snippet_packages_list().await?;
    Ok(Json(pkgs))
}

async fn handle_snippet_packages_add(
    State(state): State<AppState>,
    Json(body): Json<SnippetPackagesAddBody>,
) -> ApiResult<Json<SnippetPackage>> {
    let pkg = state
        .controller
        .snippet_packages_add(body.name, body.description, body.snippets)
        .await?;
    Ok(Json(pkg))
}

async fn handle_ssh_keys_list(
    State(state): State<AppState>,
) -> ApiResult<Json<Vec<SshKeySummary>>> {
    let keys = state.controller.ssh_keys_list().await?;
    Ok(Json(keys))
}

async fn handle_identities_list(
    State(state): State<AppState>,
) -> ApiResult<Json<Vec<IdentitySummary>>> {
    let ids = state.controller.identities_list().await?;
    Ok(Json(ids))
}

async fn handle_known_hosts_list(
    State(state): State<AppState>,
) -> ApiResult<Json<Vec<KnownHostEntry>>> {
    let kh = state.controller.known_hosts_list().await?;
    Ok(Json(kh))
}

async fn handle_vnc_open(
    State(state): State<AppState>,
    Json(body): Json<VncOpenBody>,
) -> ApiResult<Json<Value>> {
    state
        .controller
        .vnc_open(
            body.server_id,
            body.host.clone(),
            body.port,
            body.auto_connect,
        )
        .await?;
    Ok(Json(json!({
        "success": true,
        "host": body.host,
        "port": body.port,
        "autoConnect": body.auto_connect,
    })))
}

async fn handle_secrets_list(
    State(state): State<AppState>,
    Json(body): Json<ServerIdBody>,
) -> ApiResult<Json<Vec<ApiSecretSummary>>> {
    let items = state.controller.secrets_list(body.server_id).await?;
    Ok(Json(items))
}

async fn handle_secrets_add(
    State(state): State<AppState>,
    Json(body): Json<SecretsAddBody>,
) -> ApiResult<Json<Value>> {
    let id = state
        .controller
        .secrets_add(body.server_id, body.name, body.value)
        .await?;
    Ok(Json(json!({ "success": true, "id": id })))
}

async fn handle_containers_list(
    State(state): State<AppState>,
    Json(body): Json<ServerIdBody>,
) -> ApiResult<Json<Value>> {
    let output = state.controller.containers_list(body.server_id).await?;
    Ok(Json(json!({ "output": output })))
}

async fn handle_commands_list(
    State(state): State<AppState>,
    Json(body): Json<ServerIdBody>,
) -> ApiResult<Json<Value>> {
    let list = state.controller.commands_list(body.server_id).await?;
    Ok(Json(json!({ "commands": list })))
}

async fn handle_commands_add(
    State(state): State<AppState>,
    Json(body): Json<CommandsAddBody>,
) -> ApiResult<Json<Value>> {
    let id = state
        .controller
        .commands_add(body.server_id, body.name, body.cmd)
        .await?;
    Ok(Json(json!({ "success": true, "id": id })))
}

async fn handle_commands_remove(
    State(state): State<AppState>,
    Json(body): Json<CommandsRemoveBody>,
) -> ApiResult<Json<Value>> {
    state
        .controller
        .commands_remove(body.server_id, body.id)
        .await?;
    Ok(Json(json!({ "success": true })))
}

// ── Shared Vault + SshSession Backend (Desktop & Headless E2E) ────────────────

#[derive(Clone)]
pub struct LocalVaultApiController {
    vault: Arc<StdMutex<VaultManager>>,
    sessions: Arc<Mutex<HashMap<String, SshSession>>>,
    ui_tx: Option<mpsc::UnboundedSender<ApiUiEvent>>,
    access: ApiAccessControl,
    /// One lock per server so that concurrent requests share a single connection
    /// attempt instead of each opening (and leaking) their own session.
    connecting: Arc<StdMutex<HashMap<String, Arc<Mutex<()>>>>>,
}

/// A host key the API declined on the user's behalf during a connection attempt.
struct RefusedHostKey {
    host: String,
    port: u16,
    algorithm: String,
    fingerprint: String,
    expected: Option<String>,
}

impl RefusedHostKey {
    fn into_error(self) -> ApiError {
        let Self {
            host,
            port,
            algorithm,
            fingerprint,
            expected,
        } = self;
        match expected {
            Some(expected) => ApiError::forbidden(
                "host_key_changed",
                format!(
                    "The host key of {host}:{port} has CHANGED: Glyph has {expected} saved, the \
                     server now presents {algorithm} {fingerprint}. The connection was refused. \
                     This can mean the server was reinstalled or that the connection is being \
                     intercepted. Only the owner can resolve it, in the Glyph app (Known Hosts)."
                ),
            ),
            None => ApiError::forbidden(
                "host_key_unknown",
                format!(
                    "Glyph has never connected to {host}:{port}, so its host key ({algorithm} \
                     {fingerprint}) has not been verified. Ask the owner to connect to this \
                     server once in the Glyph app and confirm the fingerprint, then try again. \
                     Agent connections do not trust a new host key on their own unless the \
                     owner has enabled \"autoTrustNewHostKeys\" in Glyph's agent access settings."
                ),
            ),
        }
    }
}

impl LocalVaultApiController {
    /// `access` supplies the host-key and tunnel policies. Pass the same value to
    /// [`start_local_api`].
    pub fn new(
        vault: Arc<StdMutex<VaultManager>>,
        sessions: Arc<Mutex<HashMap<String, SshSession>>>,
        ui_tx: Option<mpsc::UnboundedSender<ApiUiEvent>>,
        access: ApiAccessControl,
    ) -> Self {
        Self {
            vault,
            sessions,
            ui_tx,
            access,
            connecting: Arc::new(StdMutex::new(HashMap::new())),
        }
    }

    fn emit_ui(&self, event: ApiUiEvent) {
        if let Some(tx) = &self.ui_tx {
            let _ = tx.send(event);
        }
    }

    fn require_server_exists(&self, server_id: &str) -> ApiResult<String> {
        let id = server_id.trim();
        if id.is_empty() {
            return Err(ApiError::bad_request("serverId is required"));
        }
        let guard = self
            .vault
            .lock()
            .map_err(|_| ApiError::internal("Vault mutex poisoned"))?;
        let server = guard
            .get_server(id)
            .ok_or_else(|| ApiError::not_found(format!("Server \"{id}\" not found")))?;
        Ok(server.name)
    }

    async fn ensure_connected(&self, server_id: &str) -> ApiResult<SshSession> {
        let server_name = self.require_server_exists(server_id)?;

        let connect_lock = {
            let mut map = self
                .connecting
                .lock()
                .map_err(|_| ApiError::internal("Connection table poisoned"))?;
            Arc::clone(map.entry(server_id.to_string()).or_default())
        };
        let _connecting = connect_lock.lock().await;

        // Copy the session out first: in edition 2021 a guard taken in the `if let`
        // scrutinee lives for the whole block, and the `remove` below would then wait
        // on a lock this task already holds.
        let cached = self.sessions.lock().await.get(server_id).cloned();
        if let Some(existing) = cached {
            if existing.is_connected().await {
                return Ok(existing);
            }
            self.sessions.lock().await.remove(server_id);
        }

        let (config, known_hosts): (ConnectionConfig, HashMap<String, String>) = {
            let guard = self
                .vault
                .lock()
                .map_err(|_| ApiError::internal("Vault mutex poisoned"))?;
            let cfg = guard
                .get_connection_config(server_id)
                .map_err(|e| ApiError::not_found(e.to_string()))?;
            let kh = guard.known_hosts_map();
            (cfg, kh)
        };

        let (event_tx, mut event_rx) = mpsc::unbounded_channel::<SessionEvent>();
        let (hk_tx, mut hk_rx) = mpsc::unbounded_channel::<HostKeyPrompt>();
        let policy = self.access.host_key_policy();
        let refused: Arc<StdMutex<Option<RefusedHostKey>>> = Arc::new(StdMutex::new(None));

        // Drain session status events when running headlessly via API.
        tokio::spawn(async move { while event_rx.recv().await.is_some() {} });

        // Nobody is in front of an API connection to read a fingerprint, so the prompt
        // is answered by policy: a changed key is never accepted, a new one only when
        // the owner opted in.
        let refused_slot = Arc::clone(&refused);
        tokio::spawn(async move {
            while let Some(prompt) = hk_rx.recv().await {
                let accept = policy == ApiHostKeyPolicy::AutoTrustFirstUse
                    && prompt.mismatch_expected.is_none();
                if !accept {
                    if let Ok(mut slot) = refused_slot.lock() {
                        *slot = Some(RefusedHostKey {
                            host: prompt.host.clone(),
                            port: prompt.port,
                            algorithm: prompt.algorithm.clone(),
                            fingerprint: prompt.fingerprint_sha256.clone(),
                            expected: prompt.mismatch_expected.clone(),
                        });
                    }
                }
                let _ = prompt.responder.send(accept);
            }
        });

        let attempt = tokio::time::timeout(
            Duration::from_secs(20),
            SshSession::connect(config, known_hosts, event_tx, hk_tx),
        )
        .await;
        let take_refused = || refused.lock().ok().and_then(|mut slot| slot.take());
        let outcome: ConnectOutcome = match attempt {
            Ok(Ok(outcome)) => outcome,
            Ok(Err(e)) => {
                return Err(match take_refused() {
                    Some(key) => key.into_error(),
                    None => ApiError::internal(format!("SSH connection failed: {e}")),
                });
            }
            Err(_) => {
                return Err(match take_refused() {
                    Some(key) => key.into_error(),
                    None => ApiError::internal("SSH connection timed out after 20s"),
                });
            }
        };

        if !outcome.newly_trusted_hosts.is_empty() {
            match self.vault.lock() {
                Ok(mut guard) => {
                    for rec in &outcome.newly_trusted_hosts {
                        log::warn!(
                            "Agent connection trusted a new host key on first use: {}:{} {} {}",
                            rec.host,
                            rec.port,
                            rec.algorithm,
                            rec.fingerprint_sha256
                        );
                        if let Err(e) = guard.trust_host_key(
                            &rec.host,
                            rec.port,
                            &rec.algorithm,
                            &rec.fingerprint_sha256,
                        ) {
                            log::warn!(
                                "Could not save host key for {}:{}: {e:#}",
                                rec.host,
                                rec.port
                            );
                        }
                    }
                }
                Err(_) => log::warn!("Vault mutex poisoned; new host keys were not saved"),
            }
            self.emit_ui(ApiUiEvent::VaultChanged);
        }

        self.sessions
            .lock()
            .await
            .insert(server_id.to_string(), outcome.session.clone());
        self.emit_ui(ApiUiEvent::SessionConnected {
            server_id: server_id.to_string(),
            server_name,
            os: outcome.os,
            session: outcome.session.clone(),
        });

        Ok(outcome.session)
    }

    /// Runs one command with a time limit and an output cap, and shows it in the
    /// server window. The command runs in its own task with a cancellation token tied
    /// to this future: if the HTTP request goes away (client disconnect, cancelled MCP
    /// call, route time limit) the remote command is sent SIGTERM and its channel is
    /// closed instead of being left running.
    async fn run_agent_command(
        &self,
        server_id: String,
        command: String,
        timeout: Duration,
    ) -> ApiResult<ApiExecResult> {
        if command.trim().is_empty() {
            return Err(ApiError::bad_request("command is required"));
        }
        let session = self.ensure_connected(&server_id).await?;
        self.emit_ui(ApiUiEvent::SwitchTab {
            server_id: server_id.clone(),
            tab: ApiUiTab::Terminal,
        });
        self.emit_ui(ApiUiEvent::AgentCommandStarted {
            server_id: server_id.clone(),
            command: command.clone(),
        });

        let cancel = CancellationToken::new();
        let _stop_on_drop = cancel.clone().drop_guard();
        let opts = ExecOptions::default()
            .with_timeout(Some(timeout))
            .with_max_output_bytes(AGENT_EXEC_MAX_OUTPUT_BYTES)
            .with_cancel(cancel);
        let joined = tokio::spawn(async move { session.exec_with(&command, opts).await }).await;

        let outcome = match joined {
            Ok(Ok(out)) => Ok(ApiExecResult::from_output(out, false, timeout)),
            Ok(Err(e)) => match e.downcast::<ExecError>() {
                Ok(ExecError::TimedOut { partial, .. }) => {
                    Ok(ApiExecResult::from_output(partial, true, timeout))
                }
                Ok(ExecError::Cancelled { .. }) => {
                    Err(ApiError::internal("The command was cancelled"))
                }
                Err(other) => Err(ApiError::internal(other.to_string())),
            },
            Err(join_err) => Err(ApiError::internal(format!(
                "The command task failed: {join_err}"
            ))),
        };

        match &outcome {
            Ok(result) => {
                let mut shown = result.output.clone();
                if let Some(reason) = result.failure_reason() {
                    if !shown.is_empty() && !shown.ends_with('\n') {
                        shown.push('\n');
                    }
                    shown.push_str(&format!("\x1b[31m[{reason}]\x1b[0m"));
                }
                self.emit_ui(ApiUiEvent::AgentCommandOutput {
                    server_id,
                    output: shown,
                });
            }
            Err(e) => self.emit_ui(ApiUiEvent::AgentCommandOutput {
                server_id,
                output: format!("\x1b[31m[Error] {}\x1b[0m", e.message),
            }),
        }
        outcome
    }
}

/// `true` for `localhost` and loopback IP addresses; an empty value counts because the
/// tunnel code substitutes `127.0.0.1` for it.
fn is_loopback_or_default(host: &str) -> bool {
    host.trim().is_empty() || is_loopback_name(host)
}

/// Resolves `.` and `..` textually, the way the server would for a path without
/// symlinks. `None` when the path climbs above its starting point.
fn normalize_remote_path(path: &str) -> Option<(bool, Vec<&str>)> {
    let absolute = path.starts_with('/');
    let mut parts: Vec<&str> = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            other => parts.push(other),
        }
    }
    Some((absolute, parts))
}

/// Refuses the deletions that are never what an agent should do through this route:
/// the root, the current directory, anything that climbs out with `..`, and a
/// recursive delete of a top-level directory such as `/etc` or `/home`. This is a
/// guard against mistakes, not a security boundary: in full-access mode the same
/// agent can run `rm` through the command tool.
fn check_delete_target(path: &str, recursive: bool) -> ApiResult<()> {
    let refuse = |why: &str| {
        Err(ApiError::bad_request(format!(
            "Refusing to delete \"{path}\": {why}"
        )))
    };
    let Some((absolute, parts)) = normalize_remote_path(path) else {
        return refuse("the path climbs above its starting directory");
    };
    if parts.is_empty() {
        return refuse("it is the root or the current directory");
    }
    if recursive && absolute && parts.len() == 1 {
        return refuse("recursive deletion of a top-level directory is not allowed");
    }
    Ok(())
}

fn parent_dir(path: &str) -> String {
    match path.trim_end_matches('/').rsplit_once('/') {
        Some(("", _)) | None => "/".to_string(),
        Some((dir, _)) => dir.to_string(),
    }
}

fn parse_container_action(action: &str) -> ApiResult<ContainerAction> {
    match action.trim().to_ascii_lowercase().as_str() {
        "start" => Ok(ContainerAction::Start),
        "stop" => Ok(ContainerAction::Stop),
        "restart" => Ok(ContainerAction::Restart),
        other => Err(ApiError::bad_request(format!(
            "Invalid container action \"{other}\" (expected start, stop, or restart)"
        ))),
    }
}

impl ApiController for LocalVaultApiController {
    fn list_servers(&self) -> BoxFuture<'_, ApiResult<Vec<ApiServerSummary>>> {
        Box::pin(async move {
            let guard = self
                .vault
                .lock()
                .map_err(|_| ApiError::internal("Vault mutex poisoned"))?;
            // Port and username as the server connects (a host in a group may store
            // port 0 and a blank username, meaning "inherit").
            Ok(guard
                .list_servers_effective()
                .into_iter()
                .map(|s| ApiServerSummary {
                    id: s.id,
                    name: s.name,
                    host: s.host,
                    username: s.username,
                    port: s.port,
                    os: s.os,
                    group_id: s.group_id,
                    tags: s.tags,
                })
                .collect())
        })
    }

    fn connect(&self, server_id: String) -> BoxFuture<'_, ApiResult<()>> {
        Box::pin(async move {
            let _ = self.ensure_connected(&server_id).await?;
            Ok(())
        })
    }

    fn disconnect(&self, server_id: String) -> BoxFuture<'_, ApiResult<()>> {
        Box::pin(async move {
            self.require_server_exists(&server_id)?;
            let removed = self.sessions.lock().await.remove(&server_id);
            if let Some(session) = removed {
                session.disconnect().await;
            }
            self.emit_ui(ApiUiEvent::SessionDisconnected { server_id });
            Ok(())
        })
    }

    fn execute(
        &self,
        server_id: String,
        command: String,
        timeout_secs: Option<u64>,
    ) -> BoxFuture<'_, ApiResult<ApiExecResult>> {
        Box::pin(async move {
            let timeout = resolve_agent_exec_timeout(timeout_secs)?;
            self.run_agent_command(server_id, command, timeout).await
        })
    }

    fn telemetry(&self, server_id: String) -> BoxFuture<'_, ApiResult<TelemetrySnapshot>> {
        Box::pin(async move {
            let session = self.ensure_connected(&server_id).await?;
            let raw = session
                .telemetry_raw()
                .await
                .map_err(|e| ApiError::internal(e.to_string()))?;
            if telemetry_unsupported(&raw) {
                return Err(ApiError::internal(
                    "Statistics are not available for this server: Glyph's statistics script \
                     produced no output. It needs a Linux host with a POSIX sh.",
                ));
            }
            let snapshot = TelemetryTracker::new().parse(&raw);
            self.emit_ui(ApiUiEvent::SwitchTab {
                server_id: server_id.clone(),
                tab: ApiUiTab::Dashboard,
            });
            self.emit_ui(ApiUiEvent::AgentTelemetryUpdated {
                server_id,
                snapshot: Box::new(snapshot.clone()),
            });
            Ok(snapshot)
        })
    }

    fn sftp_read(&self, server_id: String, path: String) -> BoxFuture<'_, ApiResult<String>> {
        Box::pin(async move {
            if path.trim().is_empty() {
                return Err(ApiError::bad_request("path is required"));
            }
            let session = self.ensure_connected(&server_id).await?;
            let content = session
                .sftp_read_text(&path)
                .await
                .map_err(|e| ApiError::internal(e.to_string()))?;
            self.emit_ui(ApiUiEvent::SwitchTab {
                server_id: server_id.clone(),
                tab: ApiUiTab::Sftp,
            });
            self.emit_ui(ApiUiEvent::AgentSftpFile {
                server_id,
                action: "read".to_string(),
                path,
                content: content.clone(),
            });
            Ok(content)
        })
    }

    fn sftp_write(
        &self,
        server_id: String,
        path: String,
        content: String,
    ) -> BoxFuture<'_, ApiResult<()>> {
        Box::pin(async move {
            if path.trim().is_empty() {
                return Err(ApiError::bad_request("path is required"));
            }
            let session = self.ensure_connected(&server_id).await?;
            session
                .sftp_write_text(&path, &content)
                .await
                .map_err(|e| ApiError::internal(e.to_string()))?;
            self.emit_ui(ApiUiEvent::SwitchTab {
                server_id: server_id.clone(),
                tab: ApiUiTab::Sftp,
            });
            self.emit_ui(ApiUiEvent::AgentSftpFile {
                server_id,
                action: "write".to_string(),
                path,
                content,
            });
            Ok(())
        })
    }

    fn sftp_list(
        &self,
        server_id: String,
        path: String,
    ) -> BoxFuture<'_, ApiResult<Vec<SftpEntry>>> {
        Box::pin(async move {
            let target_path = if path.trim().is_empty() {
                "/".to_string()
            } else {
                path.trim().to_string()
            };
            let session = self.ensure_connected(&server_id).await?;
            let entries = session
                .sftp_readdir(&target_path)
                .await
                .map_err(|e| ApiError::internal(e.to_string()))?;
            let status = format!("[MCP Agent] Listed {target_path} ({} items)", entries.len());
            self.emit_ui(ApiUiEvent::SwitchTab {
                server_id: server_id.clone(),
                tab: ApiUiTab::Sftp,
            });
            self.emit_ui(ApiUiEvent::AgentSftpDir {
                server_id,
                path: target_path,
                entries: entries.clone(),
                status,
            });
            Ok(entries)
        })
    }

    fn sftp_mkdir(&self, server_id: String, path: String) -> BoxFuture<'_, ApiResult<()>> {
        Box::pin(async move {
            let trimmed = path.trim().to_string();
            if trimmed.is_empty() {
                return Err(ApiError::bad_request("path is required"));
            }
            let session = self.ensure_connected(&server_id).await?;
            session
                .sftp_mkdir(&trimmed)
                .await
                .map_err(|e| ApiError::internal(e.to_string()))?;
            let dir = parent_dir(&trimmed);
            self.emit_ui(ApiUiEvent::SwitchTab {
                server_id: server_id.clone(),
                tab: ApiUiTab::Sftp,
            });
            self.emit_ui(ApiUiEvent::AgentSftpRefresh {
                server_id,
                dir,
                status: format!("[MCP Agent] Created folder {trimmed}"),
            });
            Ok(())
        })
    }

    fn sftp_rename(
        &self,
        server_id: String,
        old_path: String,
        new_path: String,
    ) -> BoxFuture<'_, ApiResult<()>> {
        Box::pin(async move {
            let old_trimmed = old_path.trim().to_string();
            let new_trimmed = new_path.trim().to_string();
            if old_trimmed.is_empty() || new_trimmed.is_empty() {
                return Err(ApiError::bad_request("oldPath and newPath are required"));
            }
            let session = self.ensure_connected(&server_id).await?;
            session
                .sftp_rename(&old_trimmed, &new_trimmed)
                .await
                .map_err(|e| ApiError::internal(e.to_string()))?;
            let dir = parent_dir(&new_trimmed);
            self.emit_ui(ApiUiEvent::SwitchTab {
                server_id: server_id.clone(),
                tab: ApiUiTab::Sftp,
            });
            self.emit_ui(ApiUiEvent::AgentSftpRefresh {
                server_id,
                dir,
                status: format!("[MCP Agent] Renamed {old_trimmed} -> {new_trimmed}"),
            });
            Ok(())
        })
    }

    fn sftp_chmod(
        &self,
        server_id: String,
        path: String,
        mode: u32,
    ) -> BoxFuture<'_, ApiResult<()>> {
        Box::pin(async move {
            let trimmed = path.trim().to_string();
            if trimmed.is_empty() {
                return Err(ApiError::bad_request("path is required"));
            }
            if mode > 0o7777 {
                return Err(ApiError::bad_request("mode must be <= 07777"));
            }
            let session = self.ensure_connected(&server_id).await?;
            session
                .sftp_chmod(&trimmed, mode)
                .await
                .map_err(|e| ApiError::internal(e.to_string()))?;
            let dir = parent_dir(&trimmed);
            self.emit_ui(ApiUiEvent::SwitchTab {
                server_id: server_id.clone(),
                tab: ApiUiTab::Sftp,
            });
            self.emit_ui(ApiUiEvent::AgentSftpRefresh {
                server_id,
                dir,
                status: format!("[MCP Agent] chmod {mode:o} {trimmed}"),
            });
            Ok(())
        })
    }

    fn sftp_delete(
        &self,
        server_id: String,
        path: String,
        is_dir: bool,
        recursive: bool,
    ) -> BoxFuture<'_, ApiResult<()>> {
        Box::pin(async move {
            let trimmed = path.trim().to_string();
            if trimmed.is_empty() {
                return Err(ApiError::bad_request("path is required"));
            }
            if recursive && !is_dir {
                return Err(ApiError::bad_request(
                    "recursive applies to directories only; set isDir to true",
                ));
            }
            check_delete_target(&trimmed, recursive)?;
            let session = self.ensure_connected(&server_id).await?;
            if is_dir && !recursive {
                session.sftp_remove_empty_dir(&trimmed).await.map_err(|e| {
                    ApiError::bad_request(format!(
                        "{e:#}. A directory is only removed when it is empty; pass \
                         \"recursive\": true to delete it together with everything inside it."
                    ))
                })?;
            } else {
                session
                    .sftp_delete(&trimmed, is_dir)
                    .await
                    .map_err(|e| ApiError::internal(e.to_string()))?;
            }
            let dir = parent_dir(&trimmed);
            self.emit_ui(ApiUiEvent::SwitchTab {
                server_id: server_id.clone(),
                tab: ApiUiTab::Sftp,
            });
            self.emit_ui(ApiUiEvent::AgentSftpRefresh {
                server_id,
                dir,
                status: format!("[MCP Agent] Deleted {trimmed}"),
            });
            Ok(())
        })
    }

    fn sftp_transfer(
        &self,
        source_server_id: String,
        source_path: String,
        dest_server_id: String,
        dest_path: String,
    ) -> BoxFuture<'_, ApiResult<u64>> {
        Box::pin(async move {
            let src_path = source_path.trim().to_string();
            let dst_path = dest_path.trim().to_string();
            if src_path.is_empty() || dst_path.is_empty() {
                return Err(ApiError::bad_request(
                    "sourcePath and destPath are required",
                ));
            }
            let src_name = self.require_server_exists(&source_server_id)?;
            let _ = self.require_server_exists(&dest_server_id)?;
            let src_session = self.ensure_connected(&source_server_id).await?;
            let dst_session = self.ensure_connected(&dest_server_id).await?;
            let seq = XFER_SEQ.fetch_add(1, Ordering::Relaxed);
            let xfer_id = format!("mcp-xfer-{seq}");
            let bytes = sftp_transfer_between_sessions(
                &src_session,
                &src_path,
                &dst_session,
                &dst_path,
                xfer_id,
                None,
                None,
            )
            .await
            .map_err(|e| ApiError::internal(e.to_string()))?;
            let dir = parent_dir(&dst_path);
            self.emit_ui(ApiUiEvent::SwitchTab {
                server_id: dest_server_id.clone(),
                tab: ApiUiTab::Sftp,
            });
            self.emit_ui(ApiUiEvent::AgentSftpRefresh {
                server_id: dest_server_id,
                dir,
                status: format!(
                    "[MCP Agent] Transferred {bytes} bytes from {src_name}:{src_path} -> {dst_path}"
                ),
            });
            Ok(bytes)
        })
    }

    fn tunnels_list(&self, server_id: String) -> BoxFuture<'_, ApiResult<Vec<TunnelInfo>>> {
        Box::pin(async move {
            let session = self.ensure_connected(&server_id).await?;
            self.emit_ui(ApiUiEvent::SwitchTab {
                server_id: server_id.clone(),
                tab: ApiUiTab::Tunnels,
            });
            let list = session.list_tunnels().await;
            self.emit_ui(ApiUiEvent::TunnelsChanged { server_id });
            Ok(list)
        })
    }

    fn tunnels_start(
        &self,
        server_id: String,
        local_port: u16,
        remote_host: String,
        remote_port: u16,
        protocol: String,
    ) -> BoxFuture<'_, ApiResult<TunnelInfo>> {
        Box::pin(async move {
            if remote_port == 0 {
                return Err(ApiError::bad_request("remotePort must be non-zero"));
            }
            let session = self.ensure_connected(&server_id).await?;
            self.emit_ui(ApiUiEvent::SwitchTab {
                server_id: server_id.clone(),
                tab: ApiUiTab::Tunnels,
            });
            self.emit_ui(ApiUiEvent::AgentTunnelDirection {
                server_id: server_id.clone(),
                direction: "local".to_string(),
            });
            let info = session
                .start_local_tunnel(local_port, remote_host, remote_port, protocol)
                .await
                .map_err(|e| ApiError::internal(e.to_string()))?;
            self.emit_ui(ApiUiEvent::TunnelsChanged { server_id });
            Ok(info)
        })
    }

    fn tunnels_start_remote(
        &self,
        server_id: String,
        remote_bind_addr: String,
        remote_port: u16,
        local_host: String,
        local_port: u16,
    ) -> BoxFuture<'_, ApiResult<TunnelInfo>> {
        Box::pin(async move {
            if local_port == 0 {
                return Err(ApiError::bad_request("localPort must be non-zero"));
            }
            if !self.access.settings().allow_non_loopback_remote_tunnels
                && !(is_loopback_or_default(&remote_bind_addr)
                    && is_loopback_or_default(&local_host))
            {
                return Err(ApiError::forbidden(
                    "tunnel_not_allowed",
                    "Agent-started reverse tunnels may only listen on the server's loopback \
                     address (remoteBindAddr 127.0.0.1) and forward to this computer's loopback \
                     address (localHost 127.0.0.1). Anything wider needs the owner to enable \
                     \"allowNonLoopbackRemoteTunnels\" in Glyph's agent access settings.",
                ));
            }
            let session = self.ensure_connected(&server_id).await?;
            self.emit_ui(ApiUiEvent::SwitchTab {
                server_id: server_id.clone(),
                tab: ApiUiTab::Tunnels,
            });
            self.emit_ui(ApiUiEvent::AgentTunnelDirection {
                server_id: server_id.clone(),
                direction: "remote".to_string(),
            });
            let info = session
                .start_remote_tunnel(remote_bind_addr, remote_port, local_host, local_port)
                .await
                .map_err(|e| ApiError::internal(e.to_string()))?;
            self.emit_ui(ApiUiEvent::TunnelsChanged { server_id });
            Ok(info)
        })
    }

    fn tunnels_start_socks(
        &self,
        server_id: String,
        local_port: u16,
    ) -> BoxFuture<'_, ApiResult<TunnelInfo>> {
        Box::pin(async move {
            let session = self.ensure_connected(&server_id).await?;
            self.emit_ui(ApiUiEvent::SwitchTab {
                server_id: server_id.clone(),
                tab: ApiUiTab::Tunnels,
            });
            self.emit_ui(ApiUiEvent::AgentTunnelDirection {
                server_id: server_id.clone(),
                direction: "dynamic".to_string(),
            });
            let info = session
                .start_dynamic_socks5_tunnel(local_port)
                .await
                .map_err(|e| ApiError::internal(e.to_string()))?;
            self.emit_ui(ApiUiEvent::TunnelsChanged { server_id });
            Ok(info)
        })
    }

    fn tunnels_stop(
        &self,
        server_id: String,
        local_port: u16,
        tunnel_id: Option<String>,
    ) -> BoxFuture<'_, ApiResult<()>> {
        Box::pin(async move {
            let trimmed_id = tunnel_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty());
            if trimmed_id.is_none() && local_port == 0 {
                return Err(ApiError::bad_request(
                    "Provide either tunnelId or a non-zero localPort",
                ));
            }
            let session = self.ensure_connected(&server_id).await?;
            self.emit_ui(ApiUiEvent::SwitchTab {
                server_id: server_id.clone(),
                tab: ApiUiTab::Tunnels,
            });
            if let Some(tid) = trimmed_id {
                session
                    .stop_tunnel_by_id(tid)
                    .await
                    .map_err(|e| ApiError::internal(e.to_string()))?;
            } else {
                session
                    .stop_tunnel(local_port)
                    .await
                    .map_err(|e| ApiError::internal(e.to_string()))?;
            }
            self.emit_ui(ApiUiEvent::TunnelsChanged { server_id });
            Ok(())
        })
    }

    fn secrets_list(&self, server_id: String) -> BoxFuture<'_, ApiResult<Vec<ApiSecretSummary>>> {
        Box::pin(async move {
            self.require_server_exists(&server_id)?;
            self.emit_ui(ApiUiEvent::SwitchTab {
                server_id: server_id.clone(),
                tab: ApiUiTab::Secrets,
            });
            let guard = self
                .vault
                .lock()
                .map_err(|_| ApiError::internal("Vault mutex poisoned"))?;
            Ok(guard
                .list_secrets(&server_id)
                .into_iter()
                .map(|s| ApiSecretSummary {
                    id: s.id,
                    name: s.name,
                })
                .collect())
        })
    }

    fn secrets_add(
        &self,
        server_id: String,
        name: String,
        value: String,
    ) -> BoxFuture<'_, ApiResult<String>> {
        Box::pin(async move {
            self.require_server_exists(&server_id)?;
            if name.trim().is_empty() {
                return Err(ApiError::bad_request("Secret name is required"));
            }
            self.emit_ui(ApiUiEvent::SwitchTab {
                server_id: server_id.clone(),
                tab: ApiUiTab::Secrets,
            });
            let id = {
                let mut guard = self
                    .vault
                    .lock()
                    .map_err(|_| ApiError::internal("Vault mutex poisoned"))?;
                guard
                    .add_secret(&server_id, name.trim(), &value)
                    .map_err(|e| ApiError::internal(e.to_string()))?
            };
            self.emit_ui(ApiUiEvent::SecretsChanged { server_id });
            Ok(id)
        })
    }

    fn containers_list(&self, server_id: String) -> BoxFuture<'_, ApiResult<String>> {
        Box::pin(async move {
            let session = self.ensure_connected(&server_id).await?;
            self.emit_ui(ApiUiEvent::SwitchTab {
                server_id,
                tab: ApiUiTab::Containers,
            });
            let (output, _) = session
                .list_containers()
                .await
                .map_err(|e| ApiError::internal(e.to_string()))?;
            Ok(output)
        })
    }

    fn containers_logs(
        &self,
        server_id: String,
        container_id: String,
        tail: u32,
    ) -> BoxFuture<'_, ApiResult<String>> {
        Box::pin(async move {
            let cid = container_id.trim().to_string();
            if cid.is_empty() {
                return Err(ApiError::bad_request("containerId is required"));
            }
            let session = self.ensure_connected(&server_id).await?;
            let logs = session
                .container_logs(&cid, tail)
                .await
                .map_err(|e| ApiError::bad_request(e.to_string()))?;
            self.emit_ui(ApiUiEvent::SwitchTab {
                server_id: server_id.clone(),
                tab: ApiUiTab::Containers,
            });
            self.emit_ui(ApiUiEvent::AgentContainerDetail {
                server_id,
                container_id: cid,
                show_inspect: false,
                logs: Some(logs.clone()),
                inspect: None,
            });
            Ok(logs)
        })
    }

    fn containers_inspect(
        &self,
        server_id: String,
        container_id: String,
        is_running: bool,
    ) -> BoxFuture<'_, ApiResult<ContainerDetails>> {
        Box::pin(async move {
            let cid = container_id.trim().to_string();
            if cid.is_empty() {
                return Err(ApiError::bad_request("containerId is required"));
            }
            let session = self.ensure_connected(&server_id).await?;
            let details = session
                .container_inspect(&cid, is_running)
                .await
                .map_err(|e| ApiError::bad_request(e.to_string()))?;
            self.emit_ui(ApiUiEvent::SwitchTab {
                server_id: server_id.clone(),
                tab: ApiUiTab::Containers,
            });
            self.emit_ui(ApiUiEvent::AgentContainerDetail {
                server_id,
                container_id: cid,
                show_inspect: true,
                logs: None,
                inspect: Some(Box::new(details.clone())),
            });
            Ok(details)
        })
    }

    fn containers_action(
        &self,
        server_id: String,
        container_id: String,
        action: String,
    ) -> BoxFuture<'_, ApiResult<()>> {
        Box::pin(async move {
            let cid = container_id.trim().to_string();
            if cid.is_empty() {
                return Err(ApiError::bad_request("containerId is required"));
            }
            let act = parse_container_action(&action)?;
            let session = self.ensure_connected(&server_id).await?;
            session
                .container_action(&cid, act)
                .await
                .map_err(|e| ApiError::internal(e.to_string()))?;
            self.emit_ui(ApiUiEvent::SwitchTab {
                server_id,
                tab: ApiUiTab::Containers,
            });
            Ok(())
        })
    }

    fn containers_compose(
        &self,
        server_id: String,
        dir: String,
        action: String,
    ) -> BoxFuture<'_, ApiResult<String>> {
        Box::pin(async move {
            let trimmed_dir = dir.trim().to_string();
            if trimmed_dir.is_empty() {
                return Err(ApiError::bad_request("dir is required"));
            }
            let up = match action.trim().to_ascii_lowercase().as_str() {
                "up" => true,
                "down" => false,
                other => {
                    return Err(ApiError::bad_request(format!(
                        "Invalid compose action \"{other}\" (expected up or down)"
                    )))
                }
            };
            let session = self.ensure_connected(&server_id).await?;
            let output = session
                .compose_action(&trimmed_dir, up)
                .await
                .map_err(|e| ApiError::internal(e.to_string()))?;
            self.emit_ui(ApiUiEvent::SwitchTab {
                server_id: server_id.clone(),
                tab: ApiUiTab::Containers,
            });
            self.emit_ui(ApiUiEvent::AgentComposeResult {
                server_id,
                dir: trimmed_dir,
                output: output.clone(),
            });
            Ok(output)
        })
    }

    fn commands_list(&self, server_id: String) -> BoxFuture<'_, ApiResult<Vec<CommandSnippet>>> {
        Box::pin(async move {
            self.require_server_exists(&server_id)?;
            self.emit_ui(ApiUiEvent::SwitchTab {
                server_id: server_id.clone(),
                tab: ApiUiTab::Commands,
            });
            let guard = self
                .vault
                .lock()
                .map_err(|_| ApiError::internal("Vault mutex poisoned"))?;
            Ok(guard.list_commands(&server_id))
        })
    }

    fn commands_add(
        &self,
        server_id: String,
        name: String,
        cmd: String,
    ) -> BoxFuture<'_, ApiResult<u64>> {
        Box::pin(async move {
            self.require_server_exists(&server_id)?;
            if name.trim().is_empty() || cmd.trim().is_empty() {
                return Err(ApiError::bad_request("Command name and cmd are required"));
            }
            self.emit_ui(ApiUiEvent::SwitchTab {
                server_id: server_id.clone(),
                tab: ApiUiTab::Commands,
            });
            let id = {
                let mut guard = self
                    .vault
                    .lock()
                    .map_err(|_| ApiError::internal("Vault mutex poisoned"))?;
                guard
                    .add_command(&server_id, name.trim(), cmd.trim())
                    .map_err(|e| ApiError::internal(e.to_string()))?
            };
            self.emit_ui(ApiUiEvent::CommandsChanged { server_id });
            Ok(id)
        })
    }

    fn commands_remove(&self, server_id: String, id: u64) -> BoxFuture<'_, ApiResult<()>> {
        Box::pin(async move {
            self.require_server_exists(&server_id)?;
            self.emit_ui(ApiUiEvent::SwitchTab {
                server_id: server_id.clone(),
                tab: ApiUiTab::Commands,
            });
            {
                let mut guard = self
                    .vault
                    .lock()
                    .map_err(|_| ApiError::internal("Vault mutex poisoned"))?;
                guard
                    .remove_command(&server_id, id)
                    .map_err(|e| ApiError::internal(e.to_string()))?;
            }
            self.emit_ui(ApiUiEvent::CommandsChanged { server_id });
            Ok(())
        })
    }

    fn groups_list(&self) -> BoxFuture<'_, ApiResult<Vec<ApiGroupSummary>>> {
        Box::pin(async move {
            let guard = self
                .vault
                .lock()
                .map_err(|_| ApiError::internal("Vault mutex poisoned"))?;
            let servers = guard.list_servers();
            Ok(guard
                .list_groups()
                .iter()
                .map(|g| {
                    let server_ids = servers
                        .iter()
                        .filter(|s| guard.is_server_in_group_subtree(s, &g.id))
                        .map(|s| s.id.clone())
                        .collect();
                    ApiGroupSummary {
                        id: g.id.clone(),
                        name: g.name.clone(),
                        parent_id: g.parent_id.clone(),
                        tags: g.tags.clone(),
                        server_ids,
                    }
                })
                .collect())
        })
    }

    fn groups_execute(
        &self,
        group_id: String,
        command: String,
        timeout_secs: Option<u64>,
    ) -> BoxFuture<'_, ApiResult<Vec<GroupCommandResult>>> {
        Box::pin(async move {
            let gid = group_id.trim().to_string();
            let cmd = command.trim().to_string();
            if gid.is_empty() || cmd.is_empty() {
                return Err(ApiError::bad_request("groupId and command are required"));
            }
            let timeout = resolve_agent_exec_timeout(timeout_secs)?;
            let targets: Vec<(String, String)> = {
                let guard = self
                    .vault
                    .lock()
                    .map_err(|_| ApiError::internal("Vault mutex poisoned"))?;
                if !guard.list_groups().iter().any(|g| g.id == gid) {
                    return Err(ApiError::not_found(format!("Group \"{gid}\" not found")));
                }
                guard
                    .list_servers()
                    .into_iter()
                    .filter(|s| guard.is_server_in_group_subtree(s, &gid))
                    .map(|s| (s.id, s.name))
                    .collect()
            };

            // Hosts run side by side, up to GROUP_EXEC_PARALLELISM at a time, so one
            // slow or unreachable host does not hold up the rest. Each host gets its
            // own limit (`timeout` plus time to connect), counted from when its turn
            // comes, not from the start of the call. The overall deadline is the time
            // the slowest batch can take and only acts as a backstop. Dropping this
            // future (client gone) aborts the tasks, which stops their commands.
            let per_host = timeout + GROUP_EXEC_CONNECT_ALLOWANCE;
            let overall = group_exec_overall_limit(targets.len(), timeout).ok_or_else(|| {
                ApiError::bad_request(format!(
                    "This group has {} hosts, run {} at a time, and with timeoutSeconds {} \
                     the call could take longer than the {} s a group command may run. \
                     Use a lower timeoutSeconds or a smaller group.",
                    targets.len(),
                    GROUP_EXEC_PARALLELISM,
                    timeout.as_secs(),
                    GROUP_EXEC_MAX_TOTAL.as_secs()
                ))
            })?;
            let deadline = tokio::time::Instant::now() + overall;
            let slots = Arc::new(Semaphore::new(GROUP_EXEC_PARALLELISM));
            let mut tasks: JoinSet<(usize, ApiResult<ApiExecResult>)> = JoinSet::new();
            for (idx, (server_id, _)) in targets.iter().enumerate() {
                let this = self.clone();
                let server_id = server_id.clone();
                let cmd = cmd.clone();
                let slots = Arc::clone(&slots);
                tasks.spawn(async move {
                    let run = async {
                        let _slot = slots
                            .acquire()
                            .await
                            .map_err(|_| ApiError::internal("Group command was stopped"))?;
                        match tokio::time::timeout(
                            per_host,
                            this.run_agent_command(server_id, cmd, timeout),
                        )
                        .await
                        {
                            Ok(res) => res,
                            Err(_) => Err(ApiError::timeout(format!(
                                "Not finished: this host did not complete within its time \
                                 limit plus {} s for connecting",
                                GROUP_EXEC_CONNECT_ALLOWANCE.as_secs()
                            ))),
                        }
                    };
                    let res = match tokio::time::timeout_at(deadline, run).await {
                        Ok(res) => res,
                        Err(_) => Err(ApiError::timeout(
                            "Not finished: the group command reached its overall time limit \
                             before this host completed",
                        )),
                    };
                    (idx, res)
                });
            }

            let mut outcomes: Vec<Option<ApiResult<ApiExecResult>>> =
                targets.iter().map(|_| None).collect();
            while let Some(joined) = tasks.join_next().await {
                if let Ok((idx, res)) = joined {
                    outcomes[idx] = Some(res);
                }
            }

            Ok(targets
                .into_iter()
                .zip(outcomes)
                .map(|((server_id, server_name), outcome)| match outcome {
                    Some(Ok(result)) => GroupCommandResult {
                        server_id,
                        server_name,
                        ok: result.succeeded(),
                        error: result.failure_reason(),
                        output: Some(result.output),
                        stderr: Some(result.stderr),
                        exit_code: result.exit_code,
                        timed_out: result.timed_out,
                        truncated: result.truncated,
                    },
                    Some(Err(err)) => GroupCommandResult {
                        server_id,
                        server_name,
                        ok: false,
                        output: None,
                        error: Some(err.message),
                        stderr: None,
                        exit_code: None,
                        timed_out: err.status == StatusCode::GATEWAY_TIMEOUT,
                        truncated: false,
                    },
                    None => GroupCommandResult {
                        server_id,
                        server_name,
                        ok: false,
                        output: None,
                        error: Some("The command task failed unexpectedly".to_string()),
                        stderr: None,
                        exit_code: None,
                        timed_out: false,
                        truncated: false,
                    },
                })
                .collect())
        })
    }

    fn snippet_packages_list(&self) -> BoxFuture<'_, ApiResult<Vec<SnippetPackage>>> {
        Box::pin(async move {
            let guard = self
                .vault
                .lock()
                .map_err(|_| ApiError::internal("Vault mutex poisoned"))?;
            Ok(guard.list_snippet_packages().to_vec())
        })
    }

    fn snippet_packages_add(
        &self,
        name: String,
        description: String,
        snippets: Vec<SnippetInput>,
    ) -> BoxFuture<'_, ApiResult<SnippetPackage>> {
        Box::pin(async move {
            let trimmed_name = name.trim().to_string();
            if trimmed_name.is_empty() {
                return Err(ApiError::bad_request("Package name is required"));
            }
            for s in &snippets {
                if s.name.trim().is_empty() || s.cmd.trim().is_empty() {
                    return Err(ApiError::bad_request(
                        "Each snippet requires non-empty name and cmd",
                    ));
                }
            }
            let created = {
                let mut guard = self
                    .vault
                    .lock()
                    .map_err(|_| ApiError::internal("Vault mutex poisoned"))?;
                let pkg_id = guard
                    .add_snippet_package(&trimmed_name, description.trim())
                    .map_err(|e| ApiError::internal(e.to_string()))?;
                for s in snippets {
                    guard
                        .add_package_snippet(&pkg_id, s.name.trim(), s.cmd.trim())
                        .map_err(|e| ApiError::internal(e.to_string()))?;
                }
                guard
                    .list_snippet_packages()
                    .iter()
                    .find(|p| p.id == pkg_id)
                    .cloned()
                    .ok_or_else(|| ApiError::internal("Created snippet package missing"))?
            };
            self.emit_ui(ApiUiEvent::VaultChanged);
            Ok(created)
        })
    }

    fn ssh_keys_list(&self) -> BoxFuture<'_, ApiResult<Vec<SshKeySummary>>> {
        Box::pin(async move {
            let guard = self
                .vault
                .lock()
                .map_err(|_| ApiError::internal("Vault mutex poisoned"))?;
            Ok(guard.list_ssh_keys())
        })
    }

    fn identities_list(&self) -> BoxFuture<'_, ApiResult<Vec<IdentitySummary>>> {
        Box::pin(async move {
            let guard = self
                .vault
                .lock()
                .map_err(|_| ApiError::internal("Vault mutex poisoned"))?;
            Ok(guard.list_identities())
        })
    }

    fn known_hosts_list(&self) -> BoxFuture<'_, ApiResult<Vec<KnownHostEntry>>> {
        Box::pin(async move {
            let guard = self
                .vault
                .lock()
                .map_err(|_| ApiError::internal("Vault mutex poisoned"))?;
            Ok(guard.list_known_hosts().to_vec())
        })
    }

    fn vnc_open(
        &self,
        server_id: String,
        host: String,
        port: u16,
        auto_connect: bool,
    ) -> BoxFuture<'_, ApiResult<()>> {
        Box::pin(async move {
            if port == 0 {
                return Err(ApiError::bad_request("port must be non-zero"));
            }
            let target_host = if host.trim().is_empty() {
                "127.0.0.1".to_string()
            } else {
                host.trim().to_string()
            };
            let _session = self.ensure_connected(&server_id).await?;
            self.emit_ui(ApiUiEvent::SwitchTab {
                server_id: server_id.clone(),
                tab: ApiUiTab::Vnc,
            });
            self.emit_ui(ApiUiEvent::AgentOpenVnc {
                server_id,
                host: target_host,
                port,
                auto_connect,
            });
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mcp_token_created_once_and_reused() {
        let dir = std::env::temp_dir().join(format!("glyph-api-token-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("mcp_token");

        let t1 = ensure_mcp_token(&path).expect("create token");
        assert_eq!(t1.len(), 64);
        assert!(t1.chars().all(|c| c.is_ascii_hexdigit()));

        let t2 = ensure_mcp_token(&path).expect("reuse token");
        assert_eq!(t1, t2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("glyph-api-{tag}-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn rotate_replaces_the_token() {
        let dir = temp_dir("rotate");
        let path = dir.join("mcp_token");
        let t1 = ensure_mcp_token(&path).unwrap();
        let t2 = rotate_mcp_token(&path).unwrap();
        assert_ne!(t1, t2);
        assert_eq!(t2.len(), 64);
        assert_eq!(std::fs::read_to_string(&path).unwrap().trim(), t2);
        assert_eq!(ensure_mcp_token(&path).unwrap(), t2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn handshake_proof_depends_on_token_nonce_and_port() {
        let p = handshake_proof("token-a", "aa", 15354);
        assert_eq!(p.len(), 64);
        assert_eq!(p, handshake_proof("token-a", "aa", 15354));
        assert_ne!(p, handshake_proof("token-b", "aa", 15354));
        assert_ne!(p, handshake_proof("token-a", "ab", 15354));
        assert_ne!(p, handshake_proof("token-a", "aa", 15355));
    }

    #[test]
    fn new_install_is_read_only_and_existing_install_keeps_full_access() {
        let dir = temp_dir("access-init");
        let fresh =
            ApiAccessControl::from_settings_file(dir.join("a").join("agent_access.json"), false);
        assert_eq!(fresh.settings().mode, AgentAccessMode::ReadOnly);
        assert!(fresh.write_refusal().is_some());
        assert!(fresh.blanket_refusal().is_none());
        assert_eq!(fresh.host_key_policy(), ApiHostKeyPolicy::StrictKnownHosts);

        let upgraded =
            ApiAccessControl::from_settings_file(dir.join("b").join("agent_access.json"), true);
        assert_eq!(upgraded.settings().mode, AgentAccessMode::Full);
        assert!(upgraded.write_refusal().is_none());
        // The newer protections are on for an upgraded install too.
        assert_eq!(
            upgraded.host_key_policy(),
            ApiHostKeyPolicy::StrictKnownHosts
        );
        assert!(!upgraded.settings().allow_non_loopback_remote_tunnels);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn lock_wins_over_every_mode() {
        let access = ApiAccessControl::new(AgentAccessSettings::for_existing_install());
        assert!(access.blanket_refusal().is_none());
        access.set_locked(true);
        let refusal = access.blanket_refusal().expect("locked");
        assert_eq!(refusal.status, StatusCode::LOCKED);
        assert_eq!(refusal.code, Some("locked"));
        access.set_locked(false);
        assert!(access.blanket_refusal().is_none());
    }

    #[test]
    fn settings_file_edits_are_picked_up_and_a_broken_file_refuses_access() {
        let dir = temp_dir("access-reload");
        let path = dir.join("agent_access.json");
        let access = ApiAccessControl::from_settings_file(path.clone(), true);
        assert_eq!(access.settings().mode, AgentAccessMode::Full);
        let wait = || std::thread::sleep(SETTINGS_RECHECK_INTERVAL + Duration::from_millis(200));

        std::fs::write(&path, r#"{ "mode": "off" }"#).unwrap();
        wait();
        assert_eq!(access.settings().mode, AgentAccessMode::Off);
        assert_eq!(
            access.blanket_refusal().and_then(|e| e.code),
            Some("agent_access_off")
        );

        std::fs::write(&path, "{ not json at all").unwrap();
        wait();
        assert!(access.settings_error().is_some());
        assert_eq!(
            access.blanket_refusal().and_then(|e| e.code),
            Some("agent_access_settings_invalid")
        );

        // Choosing a level in the app repairs the file.
        access
            .update_settings(AgentAccessSettings::default())
            .unwrap();
        assert!(access.settings_error().is_none());
        assert_eq!(access.settings().mode, AgentAccessMode::ReadOnly);

        // Deleting the file does not fall back to wider access.
        std::fs::remove_file(&path).unwrap();
        wait();
        assert_eq!(access.settings().mode, AgentAccessMode::ReadOnly);
        assert!(path.exists(), "the file is written back");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn deleting_a_broken_settings_file_restores_read_only_access() {
        let dir = temp_dir("access-broken-deleted");
        let path = dir.join("agent_access.json");
        let access = ApiAccessControl::from_settings_file(path.clone(), true);
        assert_eq!(access.settings().mode, AgentAccessMode::Full);
        let wait = || std::thread::sleep(SETTINGS_RECHECK_INTERVAL + Duration::from_millis(200));

        std::fs::write(&path, "{ not json at all").unwrap();
        wait();
        assert_eq!(
            access.blanket_refusal().and_then(|e| e.code),
            Some("agent_access_settings_invalid")
        );

        // The refusal says deleting the file starts again at read-only; it must.
        std::fs::remove_file(&path).unwrap();
        wait();
        assert!(access.settings_error().is_none());
        assert!(access.blanket_refusal().is_none());
        assert_eq!(access.settings().mode, AgentAccessMode::ReadOnly);
        assert!(access.write_refusal().is_some());
        assert_eq!(
            load_agent_access_settings(&path).unwrap().map(|s| s.mode),
            Some(AgentAccessMode::ReadOnly)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn group_command_limit_grows_with_batches_and_has_a_ceiling() {
        let t = Duration::from_secs(100);
        let per_host = t + GROUP_EXEC_CONNECT_ALLOWANCE;
        assert_eq!(group_exec_overall_limit(0, t), Some(Duration::ZERO));
        assert_eq!(group_exec_overall_limit(1, t), Some(per_host));
        assert_eq!(
            group_exec_overall_limit(GROUP_EXEC_PARALLELISM, t),
            Some(per_host)
        );
        // A second batch gets a full per-host limit of its own.
        assert_eq!(
            group_exec_overall_limit(GROUP_EXEC_PARALLELISM + 1, t),
            Some(per_host * 2)
        );
        assert_eq!(
            group_exec_overall_limit(2 * GROUP_EXEC_PARALLELISM, t),
            Some(per_host * 2)
        );
        // The largest per-host limit fits for one batch, not for an unbounded group.
        let max = Duration::from_secs(MAX_AGENT_EXEC_TIMEOUT_SECS);
        assert!(group_exec_overall_limit(GROUP_EXEC_PARALLELISM, max).is_some());
        assert!(group_exec_overall_limit(100 * GROUP_EXEC_PARALLELISM, max).is_none());
        // Every accepted limit is inside the route's own time limit.
        assert!(GROUP_EXEC_MAX_TOTAL < route_time_limit("/api/groups/execute"));
        assert!(
            Duration::from_secs(MAX_AGENT_EXEC_TIMEOUT_SECS) + GROUP_EXEC_CONNECT_ALLOWANCE
                <= GROUP_EXEC_MAX_TOTAL
        );
    }

    #[test]
    fn exec_timeout_has_a_default_and_a_ceiling() {
        assert_eq!(
            resolve_agent_exec_timeout(None).unwrap(),
            Duration::from_secs(DEFAULT_AGENT_EXEC_TIMEOUT_SECS)
        );
        assert_eq!(
            resolve_agent_exec_timeout(Some(MAX_AGENT_EXEC_TIMEOUT_SECS)).unwrap(),
            Duration::from_secs(MAX_AGENT_EXEC_TIMEOUT_SECS)
        );
        assert!(resolve_agent_exec_timeout(Some(0)).is_err());
        assert!(resolve_agent_exec_timeout(Some(MAX_AGENT_EXEC_TIMEOUT_SECS + 1)).is_err());
    }

    #[test]
    fn delete_guard_normalises_paths() {
        for (path, recursive) in [
            ("/", false),
            ("//", true),
            (".", false),
            ("./", false),
            ("..", false),
            ("/..", true),
            ("/var/..", false),
            ("a/../..", false),
            ("/etc", true),
            ("/home/", true),
            ("/./etc", true),
            ("/var/../etc", true),
        ] {
            assert!(
                check_delete_target(path, recursive).is_err(),
                "{path} (recursive={recursive}) should be refused"
            );
        }
        for (path, recursive) in [
            ("/etc", false),
            ("/var/www/old", true),
            ("relative/dir", true),
            ("/tmp/a.txt", false),
        ] {
            assert!(
                check_delete_target(path, recursive).is_ok(),
                "{path} (recursive={recursive}) should be allowed"
            );
        }
    }

    #[test]
    fn loopback_names_and_host_headers() {
        for ok in [
            "127.0.0.1",
            "localhost",
            "LOCALHOST",
            "::1",
            "[::1]",
            "127.8.9.1",
        ] {
            assert!(is_loopback_name(ok), "{ok}");
        }
        for bad in [
            "0.0.0.0",
            "192.168.1.2",
            "example.com",
            "",
            "localhost.evil.example",
        ] {
            assert!(!is_loopback_name(bad), "{bad}");
        }
        assert!(is_loopback_or_default(""));
        assert_eq!(host_header_name("127.0.0.1:15354"), "127.0.0.1");
        assert_eq!(host_header_name("[::1]:15354"), "::1");
        assert_eq!(host_header_name("localhost"), "localhost");
        assert_eq!(host_header_name("evil.example:80"), "evil.example");
    }

    #[test]
    fn constant_time_eq_checks_exact_match() {
        assert!(constant_time_eq(b"abc123", b"abc123"));
        assert!(!constant_time_eq(b"abc123", b"abc124"));
        assert!(!constant_time_eq(b"abc", b"abcd"));
        assert!(!constant_time_eq(b"", b""));
    }
}
