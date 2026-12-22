//! The desktop application: its state, messages and the event bus.
//!
//! `GlyphApp::update` only dispatches. The handlers live in the submodules of
//! `app/`, one per area, each adding an `impl GlyphApp` block:
//!
//! - `boot`: start-up, the subscription, desktop preferences, the local API
//! - `tick`: the periodic tick (splash, idle lock, polling, tray commands)
//! - `lock`: the app lock
//! - `windows`: opening, closing and quitting windows, session events
//! - `view`: drawing the windows
//! - `overlays`: palette, activity log, Tab and Escape handling
//! - `connect`: connection attempts and their host-key / login questions
//! - `bus_events`, `api_events`: results of background work and agent requests
//! - `manager`, `modals`, `ssh_keys`, `dialog_results`: the main window and its dialogs
//! - `terminal`, `sftp`, `containers`, `vnc`, `tunnels`, `snippets_and_secrets`: server window pages
//! - `updates`, `clipboard`
//!
//! Some handlers for the same areas live outside this module, in the
//! `*_handlers.rs` files next to it.

use crate::theme::{
    dark_900_bg, glyph_theme, APP_VERSION, FONT_UI, IBM_PLEX_MONO_BOLD, IBM_PLEX_MONO_MEDIUM,
    IBM_PLEX_MONO_REGULAR, IBM_PLEX_SANS_BOLD, IBM_PLEX_SANS_MEDIUM, IBM_PLEX_SANS_REGULAR,
    IBM_PLEX_SANS_SEMIBOLD, LOGO_PNG,
};
use crate::tray::{TrayCommand, TrayManager};
use crate::ui::commands_page::{self, CommandsPageMsg, CommandsPageState};
use crate::ui::containers_page::{
    self, ContainerSubTab, ContainerTabDetail, ContainersPageMsg, ContainersPageState,
};
use crate::ui::dashboard::{self, DashboardMsg, DashboardState};
use crate::ui::icons;
use crate::ui::logger_panel::{self, ActivityLoggerState, LogLevel, LoggerMsg};
use crate::ui::manager::{ManagerMsg, ServerFormState};
use crate::ui::modals::{
    ConnectingModalState, DeleteConfirmState, ExportModalState, HostKeyPromptUi, ImportModalState,
    ImportStep, ManagerModal, MobileModalState, ModalMsg, SshKeysModalState,
};
use crate::ui::os_logo;
use crate::ui::quick_terminal::QuickTransport;
use crate::ui::secrets_page::{self, SecretsBundleMode, SecretsPageMsg, SecretsPageState};
use crate::ui::sftp_page::{self, SftpEditorState, SftpPageMsg, SftpPageState, SftpPrompt};
use crate::ui::sidebar::{self, ServerTab, SidebarMsg};
use crate::ui::splash;
use crate::ui::terminal_page::{self, TerminalPageMsg, TerminalPageState};
use crate::ui::titlebar::{self, TitleBarMsg};
use crate::ui::tunnels_page::{self, TunnelsPageMsg, TunnelsPageState, UiTunnelDirection};
use crate::ui::update_modal::{self, AppUpdateState, UpdateMsg, UpdateStage};
use crate::ui::vnc_page::{self, VncPageMsg, VncPageState};
use glyph_api::{
    default_mcp_token_path, start_local_api_with_rotated_token, ApiAccessControl, ApiUiEvent,
    ApiUiTab, LocalApiHandle, LocalVaultApiController, DEFAULT_API_PORT,
};
use glyph_core::agent_access::{agent_access_settings_path, AgentAccessSettings};
use glyph_core::containers::{ContainerDetails, ContainerSummary};
use glyph_core::mcp_config::{
    auto_install_mcp_client, build_config_snippet, scan_mcp_clients, write_mcp_config_at,
};
use glyph_core::models::{
    CommandSnippet, KnownHostEntry, SecretSummary, ServerEntry, ServerSummary, SshKeySummary,
};
use glyph_core::sftp::{join_remote_path, SftpEntry, SftpProgress};
use glyph_core::ssh::{
    HostKeyPrompt, SessionEvent, ShellEvent, ShellHandle, SshSession, TrustedHostRecord,
};
use glyph_core::tunnels::TunnelInfo;
use glyph_core::updater::{
    download_update_asset, ensure_rustls_ring_provider, fetch_latest_release, is_newer_version,
    launch_update_installer, DownloadedUpdate, ReleaseInfo, UpdateDownloadProgress,
    UpdateInstallKind,
};
use glyph_core::vault::VaultManager;
use glyph_terminal::TerminalEvent;
use glyph_vnc::{connect_vnc_stream, VncClientHandle, VncEvent, VncUiEvent};
use iced::futures::future::pending;
use iced::futures::{SinkExt, Stream};
use iced::widget::{container, row, stack, text_editor};
#[cfg(target_os = "windows")]
use iced::window::settings::platform::CornerPreference;
use iced::{window, Element, Length, Size, Subscription, Task, Theme};
use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, oneshot, Mutex as AsyncMutex};

mod api_events;
mod boot;
mod bus_events;
mod clipboard;
mod connect;
mod containers;
mod dialog_results;
mod lock;
mod manager;
mod modals;
mod overlays;
mod sftp;
mod snippets_and_secrets;
mod ssh_keys;
mod terminal;
mod tick;
mod tunnels;
mod updates;
mod view;
mod vnc;
mod windows;

// Used by the rest of the crate.
pub(crate) use boot::{effective_api_port, effective_mcp_token_path};
pub use boot::{preopen_vault, request_show_from_running_instance};
pub(crate) use clipboard::{clipboard_get, clipboard_set};
pub(crate) use lock::lock_attempt_message;
pub(crate) use overlays::palette_step;
pub(crate) use sftp::{remote_parent, spawn_sftp_readdir_peer};
pub(crate) use tunnels::{bind_address_is_public, normalize_remote_bind_address};
pub(crate) use windows::server_window_settings;

// Shared between the submodules of `app`.
use boot::{api_handle_cell, DesktopPrefs};
use clipboard::{clipboard_fingerprint, clipboard_set_secret, CLIPBOARD_SECRET_SECS};
use connect::PendingConnect;
use containers::{spawn_list_containers, spawn_load_container_detail};
use lock::blocked_while_locked;
use overlays::{focus_input, scope_layers};
use sftp::{spawn_sftp_readdir, unique_sibling_path};
use tunnels::spawn_list_tunnels;
use updates::{is_current_download, startup_update_check_task};
use vnc::spawn_vnc_connect;
use windows::manager_window_settings;

// ── Global Async Event Bus ────────────────────────────────────────────────────

#[derive(Clone)]
pub enum BusEvent {
    Session(window::Id, SessionEvent),
    ShellOpened {
        window_id: window::Id,
        tab_id: String,
        handle: ShellHandle,
    },
    ConnectLog {
        attempt: u64,
        line: String,
    },
    AuthPrompt {
        attempt: u64,
        prompt_id: u64,
        name: String,
        instructions: String,
        prompts: Vec<(String, bool)>,
    },
    HostKeyPrompt {
        attempt: u64,
        prompt_id: u64,
        host: String,
        port: u16,
        algorithm: String,
        fingerprint_sha256: String,
        mismatch_expected: Option<String>,
    },
    ConnectSucceeded {
        attempt: u64,
        server_id: String,
        session: SshSession,
        detected_os: Option<String>,
        newly_trusted: Vec<TrustedHostRecord>,
        event_tx: mpsc::UnboundedSender<SessionEvent>,
        window_slot: Arc<Mutex<Option<window::Id>>>,
    },
    ConnectFailed {
        attempt: u64,
        server_id: String,
        error: String,
    },
    LocalDirListed(
        window::Id,
        Result<(String, Vec<sftp_page::LocalFsEntry>), String>,
    ),
    /// A "-> Local" download knows whether its target file already exists.
    DownloadTargetChecked {
        window_id: window::Id,
        remote_path: String,
        local_path: PathBuf,
        exists: bool,
    },
    /// Another launch of Glyph asked this one to come to the front.
    ShowRequested,
    /// Another process (CLI, sync, a second copy) rewrote the vault file.
    VaultChangedOnDisk,
    SshKeyDeployed {
        key_id: String,
        server_id: String,
        result: Result<String, String>,
    },
    Api(ApiUiEvent),
    SftpListed(window::Id, String, Result<Vec<SftpEntry>, String>),
    SftpFileRead(window::Id, String, Result<String, String>),
    SftpFileSaved(window::Id, String, Result<(), String>),
    SftpActionDone(window::Id, Result<String, String>),
    SftpProgress(window::Id, SftpProgress),
    SftpPeerListed(window::Id, String, Result<Vec<SftpEntry>, String>),
    /// A queued transfer got a free slot and is now running.
    SftpTransferStarted(window::Id, String),
    SftpTransferFinished(window::Id, String, Result<String, String>),
    QuickTerminalData(window::Id, Vec<u8>),
    QuickTerminalClosed(window::Id, Option<String>),
    QuickTelnetConnected(window::Id, Result<glyph_core::telnet::TelnetHandle, String>),
    GroupRunHostDone {
        server_id: String,
        result: Result<String, String>,
    },
    TunnelsListed(window::Id, Vec<TunnelInfo>),
    TunnelOpDone(window::Id, Result<Vec<TunnelInfo>, String>),
    ContainersListed(window::Id, Result<Vec<ContainerSummary>, String>),
    ContainerActionDone(window::Id, Result<(), String>),
    ContainerDetailLoaded {
        window_id: window::Id,
        id: String,
        logs: Result<String, String>,
        inspect: Result<ContainerDetails, String>,
    },
    ContainerUpdateDone(window::Id, String, Result<String, String>),
    ComposeDone(window::Id, Result<String, String>),
    VncConnected(window::Id, Result<VncClientHandle, String>),
    VncEvent(window::Id, VncEvent),
    /// A result of the Start VNC flow, handled like the page's own messages.
    VncSetup(window::Id, VncPageMsg),
    OsIconFetched(String, Vec<u8>),
    /// Carries the id of the download it belongs to (see `update_cancel`).
    UpdateDownloadProgress(u64, UpdateDownloadProgress),
    UpdateDownloadFinished(u64, Result<DownloadedUpdate, String>),
}

impl fmt::Debug for BusEvent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Session(wid, ev) => f.debug_tuple("Session").field(wid).field(ev).finish(),
            Self::ShellOpened {
                window_id, tab_id, ..
            } => f
                .debug_struct("ShellOpened")
                .field("window_id", window_id)
                .field("tab_id", tab_id)
                .finish(),
            Self::ConnectLog { attempt, line } => f
                .debug_struct("ConnectLog")
                .field("attempt", attempt)
                .field("line", line)
                .finish(),
            Self::AuthPrompt {
                attempt, prompt_id, ..
            } => f
                .debug_struct("AuthPrompt")
                .field("attempt", attempt)
                .field("prompt_id", prompt_id)
                .finish(),
            Self::LocalDirListed(wid, _) => f.debug_tuple("LocalDirListed").field(wid).finish(),
            Self::DownloadTargetChecked {
                window_id, exists, ..
            } => f
                .debug_struct("DownloadTargetChecked")
                .field("window_id", window_id)
                .field("exists", exists)
                .finish(),
            Self::ShowRequested => f.write_str("ShowRequested"),
            Self::VaultChangedOnDisk => f.write_str("VaultChangedOnDisk"),
            Self::HostKeyPrompt {
                attempt,
                prompt_id,
                host,
                port,
                ..
            } => f
                .debug_struct("HostKeyPrompt")
                .field("attempt", attempt)
                .field("prompt_id", prompt_id)
                .field("host", host)
                .field("port", port)
                .finish(),
            Self::ConnectSucceeded {
                server_id,
                detected_os,
                ..
            } => f
                .debug_struct("ConnectSucceeded")
                .field("server_id", server_id)
                .field("detected_os", detected_os)
                .finish(),
            Self::ConnectFailed {
                server_id, error, ..
            } => f
                .debug_struct("ConnectFailed")
                .field("server_id", server_id)
                .field("error", error)
                .finish(),
            Self::SshKeyDeployed {
                key_id,
                server_id,
                result,
            } => f
                .debug_struct("SshKeyDeployed")
                .field("key_id", key_id)
                .field("server_id", server_id)
                .field("result", result)
                .finish(),
            Self::Api(ev) => f.debug_tuple("Api").field(ev).finish(),
            Self::SftpListed(wid, path, _) => {
                f.debug_tuple("SftpListed").field(wid).field(path).finish()
            }
            Self::SftpFileRead(wid, path, _) => f
                .debug_tuple("SftpFileRead")
                .field(wid)
                .field(path)
                .finish(),
            Self::SftpFileSaved(wid, path, _) => f
                .debug_tuple("SftpFileSaved")
                .field(wid)
                .field(path)
                .finish(),
            Self::SftpActionDone(wid, _) => f.debug_tuple("SftpActionDone").field(wid).finish(),
            Self::SftpProgress(wid, p) => f
                .debug_tuple("SftpProgress")
                .field(wid)
                .field(&p.filename)
                .finish(),
            Self::SftpPeerListed(wid, path, _) => f
                .debug_tuple("SftpPeerListed")
                .field(wid)
                .field(path)
                .finish(),
            Self::SftpTransferStarted(wid, tid) => f
                .debug_tuple("SftpTransferStarted")
                .field(wid)
                .field(tid)
                .finish(),
            Self::SftpTransferFinished(wid, tid, _) => f
                .debug_tuple("SftpTransferFinished")
                .field(wid)
                .field(tid)
                .finish(),
            Self::QuickTerminalData(wid, b) => f
                .debug_tuple("QuickTerminalData")
                .field(wid)
                .field(&b.len())
                .finish(),
            Self::QuickTerminalClosed(wid, _) => {
                f.debug_tuple("QuickTerminalClosed").field(wid).finish()
            }
            Self::QuickTelnetConnected(wid, _) => {
                f.debug_tuple("QuickTelnetConnected").field(wid).finish()
            }
            Self::GroupRunHostDone { server_id, .. } => f
                .debug_struct("GroupRunHostDone")
                .field("server_id", server_id)
                .finish(),
            Self::TunnelsListed(wid, list) => f
                .debug_tuple("TunnelsListed")
                .field(wid)
                .field(&list.len())
                .finish(),
            Self::TunnelOpDone(wid, _) => f.debug_tuple("TunnelOpDone").field(wid).finish(),
            Self::ContainersListed(wid, _) => f.debug_tuple("ContainersListed").field(wid).finish(),
            Self::ContainerActionDone(wid, _) => {
                f.debug_tuple("ContainerActionDone").field(wid).finish()
            }
            Self::ContainerDetailLoaded { window_id, id, .. } => f
                .debug_struct("ContainerDetailLoaded")
                .field("window_id", window_id)
                .field("id", id)
                .finish(),
            Self::ContainerUpdateDone(wid, id, _) => f
                .debug_tuple("ContainerUpdateDone")
                .field(wid)
                .field(id)
                .finish(),
            Self::ComposeDone(wid, _) => f.debug_tuple("ComposeDone").field(wid).finish(),
            Self::VncConnected(wid, _) => f.debug_tuple("VncConnected").field(wid).finish(),
            Self::VncEvent(wid, _) => f.debug_tuple("VncEvent").field(wid).finish(),
            Self::VncSetup(wid, _) => f.debug_tuple("VncSetup").field(wid).finish(),
            Self::OsIconFetched(slug, bytes) => f
                .debug_tuple("OsIconFetched")
                .field(slug)
                .field(&bytes.len())
                .finish(),
            Self::UpdateDownloadProgress(id, p) => f
                .debug_struct("UpdateDownloadProgress")
                .field("download", id)
                .field("percent", &p.percent)
                .finish(),
            Self::UpdateDownloadFinished(id, r) => f
                .debug_tuple("UpdateDownloadFinished")
                .field(id)
                .field(&r.as_ref().map(|d| &d.asset_name))
                .finish(),
        }
    }
}

type BusChannelPair = (
    mpsc::UnboundedSender<BusEvent>,
    Mutex<Option<mpsc::UnboundedReceiver<BusEvent>>>,
);

static BUS: OnceLock<BusChannelPair> = OnceLock::new();

fn bus_cell() -> &'static BusChannelPair {
    BUS.get_or_init(|| {
        let (tx, rx) = mpsc::unbounded_channel();
        (tx, Mutex::new(Some(rx)))
    })
}

pub fn app_bus_sender() -> mpsc::UnboundedSender<BusEvent> {
    bus_cell().0.clone()
}

/// Id of the first terminal tab of a server window.
pub(crate) use crate::ui::terminal_page::MAIN_TAB_ID;

fn bus_stream() -> impl Stream<Item = BusEvent> {
    iced::stream::channel(256, async |mut output| {
        let rx_opt = bus_cell().1.lock().ok().and_then(|mut g| g.take());
        if let Some(mut rx) = rx_opt {
            while let Some(ev) = rx.recv().await {
                if output.send(ev).await.is_err() {
                    break;
                }
            }
        }
        pending::<()>().await;
    })
}

// ── Top-Level Messages & State ────────────────────────────────────────────────

#[derive(Debug, Clone)]
pub enum Message {
    Tick,
    LocalApiStarted(Result<u16, String>),
    Bus(BusEvent),
    WindowCloseRequested(window::Id),
    WindowOpened(window::Id),
    WindowResized(window::Id, Size),
    WindowDragResize(window::Id, window::Direction),
    WindowFocused(window::Id),
    WindowUnfocused(window::Id),
    TitleBar(window::Id, TitleBarMsg),
    Manager(ManagerMsg),
    Modal(ModalMsg),
    Sidebar(window::Id, SidebarMsg),
    Dashboard(window::Id, DashboardMsg),
    Terminal(window::Id, TerminalPageMsg),
    Sftp(window::Id, SftpPageMsg),
    Commands(window::Id, CommandsPageMsg),
    Secrets(window::Id, SecretsPageMsg),
    Tunnels(window::Id, TunnelsPageMsg),
    Containers(window::Id, ContainersPageMsg),
    Vnc(window::Id, VncPageMsg),

    FileHovered(window::Id),
    FileDropped(window::Id, PathBuf),
    FilesHoveredLeft(window::Id),

    UserActivity,
    LockScreen(crate::ui::lock_screen::LockScreenMsg),
    TogglePalette,
    ToggleLogger,
    /// Escape pressed in the given window.
    GlobalEscape(window::Id),
    /// Tab (`true`) or Shift+Tab pressed in the given window.
    FocusStep(window::Id, bool),
    /// Ctrl/Cmd+S pressed in the given window.
    SaveShortcut(window::Id),
    PaletteKeyNav(bool),
    Palette(crate::ui::palette::PaletteMsg),
    Logger(LoggerMsg),
    HostModalAction(crate::ui::host_modals::HostModalMsg),
    QuickTerminal(window::Id, crate::ui::quick_terminal::QuickTerminalMsg),
    IdentityKeyFilePicked(Option<String>),
    ImportHostsSshFilePicked(Option<String>),
    ExportSshConfigDone(Result<Option<String>, String>),
    ImportPuttyFileLoaded(Result<Option<(String, String)>, String>),
    CloudHostsFetched(Result<Vec<glyph_core::models::ServerConfigInput>, String>),
    SyncFolderPicked(Option<String>),
    SyncFinished(Result<String, String>),

    FormPrivateKeyPicked(Option<String>),
    ExportFinished(Result<Option<String>, String>),
    ImportFileLoaded(Result<Option<(String, String)>, String>),
    SshKeyFileLoaded(Result<Option<(String, String)>, String>),
    CustomMcpPathPicked(Option<String>),
    MobileReleaseFetched(Result<ReleaseInfo, String>),
    DesktopUpdateChecked {
        silent: bool,
        result: Result<ReleaseInfo, String>,
    },
    Update(UpdateMsg),
    SftpUploadPicked(window::Id, Vec<PathBuf>),
    SftpDownloadSavePicked(window::Id, String, Option<PathBuf>),
    SecretsExportDone(window::Id, Result<Option<String>, String>),
    SecretsImportLoaded(window::Id, Result<Option<String>, String>),

    /// Reconnect / close buttons of a window whose session ended.
    ServerWindow(window::Id, ServerWindowMsg),
    /// Answer to the question a server window is asking (unsaved file, overwrite).
    WindowConfirm(window::Id, ConfirmChoice),
    AppLockChecked(Result<glyph_core::models::AppLockAttempt, String>),
    AppLockSaved(Result<(), String>),
    SshKeyStored(Result<SshKeySummary, String>),
    ImportDecoded(Result<Vec<ServerEntry>, String>),
    SecretsImported(window::Id, Result<(usize, Vec<SecretSummary>), String>),
    ClipboardClearDue(u64),
}

#[derive(Debug, Clone)]
pub enum ServerWindowMsg {
    Reconnect,
    CloseWindow,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfirmChoice {
    /// Save the file / replace the existing file.
    Primary,
    /// Discard the changes / keep both files.
    Secondary,
    Cancel,
}

/// What the user was doing when unsaved editor text got in the way.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EditorFollowUp {
    CloseEditor,
    CloseWindow,
    Quit,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum WindowConfirm {
    UnsavedEditor {
        path: String,
        then: EditorFollowUp,
    },
    OverwriteLocal {
        remote_path: String,
        local_path: PathBuf,
    },
}

/// What to do with an open remote editor before something replaces or closes it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EditorGuard {
    /// Nothing unsaved: go ahead.
    Proceed,
    /// Unsaved text: ask the user first.
    Ask,
    /// A save is running: wait for it instead of racing it.
    Busy,
}

pub(crate) fn editor_guard(editor: Option<(bool, bool)>) -> EditorGuard {
    match editor {
        Some((_, true)) => EditorGuard::Busy,
        Some((true, false)) => EditorGuard::Ask,
        _ => EditorGuard::Proceed,
    }
}

pub(crate) struct ServerWindowState {
    pub(crate) server: ServerSummary,
    pub(crate) session: SshSession,
    pub(crate) active_tab: ServerTab,
    pub(crate) dashboard: DashboardState,
    pub(crate) terminal: TerminalPageState,
    pub(crate) sftp: SftpPageState,
    pub(crate) commands: CommandsPageState,
    pub(crate) secrets: SecretsPageState,
    pub(crate) tunnels: TunnelsPageState,
    pub(crate) containers: ContainersPageState,
    pub(crate) vnc: VncPageState,
    pub(crate) last_container_poll: Instant,
    pub(crate) cached_commands: Vec<CommandSnippet>,
    pub(crate) cached_secrets: Vec<SecretSummary>,
    pub(crate) window_size: Size,
    /// Why the session ended. The window stays open so its scrollback and any
    /// unsaved editor text survive, and offers to reconnect.
    pub(crate) disconnected: Option<String>,
    /// Pauses reading from the server while the UI is behind on terminal output.
    pub(crate) output_gate: glyph_core::ssh::OutputGate,
    pub(crate) confirm: Option<WindowConfirm>,
    /// What to do once the save the user chose in the unsaved-file question is done.
    pub(crate) editor_after_save: Option<EditorFollowUp>,
}

/// Terminal output the UI may have outstanding per window before reads pause.
const OUTPUT_GATE_BYTES: usize = 4 * 1024 * 1024;

impl ServerWindowState {
    fn new(
        server: ServerSummary,
        session: SshSession,
        cached_commands: Vec<CommandSnippet>,
        cached_secrets: Vec<SecretSummary>,
    ) -> Self {
        Self {
            server,
            session,
            active_tab: ServerTab::Dashboard,
            dashboard: DashboardState::default(),
            terminal: TerminalPageState::default(),
            sftp: SftpPageState::default(),
            commands: CommandsPageState::default(),
            secrets: SecretsPageState::default(),
            tunnels: TunnelsPageState::default(),
            containers: ContainersPageState::default(),
            vnc: VncPageState::default(),
            last_container_poll: Instant::now(),
            cached_commands,
            cached_secrets,
            window_size: Size::new(1280.0, 820.0),
            disconnected: None,
            output_gate: glyph_core::ssh::OutputGate::new(OUTPUT_GATE_BYTES),
            confirm: None,
            editor_after_save: None,
        }
    }

    fn editor_guard(&self) -> EditorGuard {
        editor_guard(self.sftp.editor.as_ref().map(|e| (e.dirty, e.saving)))
    }

    /// Closes the innermost prompt, menu or confirmation of the given page.
    /// Returns false when nothing was open.
    fn close_innermost(&mut self, tab: ServerTab) -> bool {
        match tab {
            ServerTab::Dashboard => self.dashboard.active_modal.take().is_some(),
            ServerTab::Terminal => self.terminal.close_innermost(),
            ServerTab::Sftp => self.sftp.close_innermost(),
            ServerTab::Commands => self.commands.close_innermost(),
            ServerTab::Secrets => self.secrets.close_innermost(),
            ServerTab::Tunnels => self.tunnels.confirm_delete.cancel(),
            ServerTab::Containers => std::mem::take(&mut self.containers.confirm_compose_down),
            ServerTab::Vnc => false,
        }
    }

    /// An agent may switch tabs or replace the open file only when that cannot
    /// cost the user unsaved text.
    fn agent_may_change_view(&self) -> bool {
        self.editor_guard() == EditorGuard::Proceed && self.confirm.is_none()
    }
}

pub struct GlyphApp {
    pub(crate) vault: Arc<Mutex<VaultManager>>,
    pub(crate) api_sessions: Arc<AsyncMutex<HashMap<String, SshSession>>>,
    pub(crate) servers: Vec<ServerSummary>,
    pub(crate) ssh_keys: Vec<SshKeySummary>,
    pub(crate) known_hosts: Vec<KnownHostEntry>,
    pub(crate) tray: Option<TrayManager>,
    pub(crate) tray_initialized: bool,

    pub(crate) groups: Vec<glyph_core::models::HostGroup>,
    pub(crate) identities: Vec<glyph_core::models::IdentitySummary>,
    pub(crate) snippet_packages: Vec<glyph_core::models::SnippetPackage>,
    pub(crate) highlight_rules: Vec<glyph_core::models::HighlightRule>,
    pub(crate) compiled_highlights: Vec<glyph_terminal::CompiledHighlightRule>,
    pub(crate) app_lock_cfg: glyph_core::models::AppLockConfig,

    pub(crate) manager_window: Option<window::Id>,
    pub(crate) manager_size: Size,
    pub(crate) manager_visible: bool,
    pub(crate) manager_search: String,
    pub(crate) selected_group_filter: Option<String>,
    pub(crate) selected_tag_filter: Option<String>,
    pub(crate) show_splash: bool,
    pub(crate) splash_started_at: Option<Instant>,
    pub(crate) splash_alpha: f32,
    pub(crate) boot_tick_count: u8,
    pub(crate) disconnect_banner: Option<String>,
    pub(crate) form: Option<ServerFormState>,
    pub(crate) modal: Option<ManagerModal>,
    pub(crate) host_modal: Option<crate::ui::host_modals::HostModal>,
    pub(crate) host_modal_window: Option<window::Id>,
    pub(crate) palette: crate::ui::palette::CommandPaletteState,
    pub(crate) logger: ActivityLoggerState,
    pub(crate) focused_window: Option<window::Id>,
    pub(crate) launched_by_mcp: bool,
    /// Lock state and agent access settings shared with the local API. `update`
    /// copies `locked` into it after every message.
    pub(crate) api_access: ApiAccessControl,
    /// Why the local API is not listening, when it failed to start. Settings
    /// shows this instead of an address that nothing answers on.
    pub(crate) api_start_error: Option<String>,
    pub(crate) locked: bool,
    pub(crate) lock_screen: crate::ui::lock_screen::LockScreenState,
    pub(crate) last_activity: Instant,
    pub(crate) connect_started_at: Option<Instant>,

    pub(crate) server_windows: BTreeMap<window::Id, ServerWindowState>,
    pub(crate) quick_windows: BTreeMap<window::Id, crate::ui::quick_terminal::QuickTerminalState>,
    pub(crate) transfer_cancels: HashMap<String, tokio_util::sync::CancellationToken>,
    pub(crate) updater: AppUpdateState,
    /// The running update download: its id and cancel token. Events from a
    /// download that is not this one (cancelled or replaced) are ignored.
    pub(crate) update_cancel: Option<(u64, tokio_util::sync::CancellationToken)>,
    pub(crate) is_quitting: bool,
    pub(crate) pending_connect: Option<PendingConnect>,
    pub(crate) prefs: DesktopPrefs,
    pub(crate) data_dir: PathBuf,
    /// Cached so that drawing a window never waits for the vault lock.
    pub(crate) encryption_available: bool,
    /// Generation of the secret most recently copied to the clipboard.
    pub(crate) clipboard_secret: Option<(u64, u64)>,
}

/// Runs a blocking vault operation off the UI thread.
fn vault_job<T: Send + 'static>(
    vault: &Arc<Mutex<VaultManager>>,
    job: impl FnOnce(&mut VaultManager) -> anyhow::Result<T> + Send + 'static,
) -> impl std::future::Future<Output = Result<T, String>> + Send + 'static {
    let vault = Arc::clone(vault);
    async move {
        tokio::task::spawn_blocking(move || {
            let mut guard = vault.lock().unwrap_or_else(|p| p.into_inner());
            job(&mut guard).map_err(|e| format!("{e:#}"))
        })
        .await
        .map_err(|e| format!("Background task failed: {e}"))?
    }
}

pub fn run() -> iced::Result {
    iced::daemon(GlyphApp::boot, GlyphApp::update, GlyphApp::view)
        .title(GlyphApp::title)
        .theme(GlyphApp::theme)
        .subscription(GlyphApp::subscription)
        .font(IBM_PLEX_SANS_REGULAR)
        .font(IBM_PLEX_SANS_MEDIUM)
        .font(IBM_PLEX_SANS_SEMIBOLD)
        .font(IBM_PLEX_SANS_BOLD)
        .font(IBM_PLEX_MONO_REGULAR)
        .font(IBM_PLEX_MONO_MEDIUM)
        .font(IBM_PLEX_MONO_BOLD)
        .font(icons::LUCIDE_FONT_BYTES)
        .default_font(FONT_UI)
        .antialiasing(true)
        .run()
}

impl GlyphApp {
    fn update(&mut self, msg: Message) -> Task<Message> {
        let was_locked = self.locked;
        // A window that appears or gains focus while locked gets the cursor in
        // the passcode box.
        let refocus_lock = matches!(msg, Message::WindowOpened(_) | Message::WindowFocused(_));
        let mut task = if self.locked && blocked_while_locked(&msg) {
            Task::none()
        } else {
            self.update_inner(msg)
        };
        if self.locked && (!was_locked || refocus_lock) {
            task = Task::batch([task, focus_input(crate::ui::focus::LOCK_INPUT)]);
        }
        // Every path that locks or unlocks goes through a message, so mirroring the
        // flag here keeps the local API in step without touching each of them.
        self.api_access.set_locked(self.locked);
        if self.locked != was_locked {
            if self.locked {
                self.on_locked();
            }
            if let Some(tray) = &self.tray {
                tray.set_locked(self.locked);
            }
        }
        // The Connecting dialog is the only handle the user has on an attempt. When
        // it goes away for any reason (Cancel, Escape, another dialog), the attempt
        // is cancelled and any question it asked is answered "no".
        let dialog_attempt_open = matches!(
            (&self.modal, &self.pending_connect),
            (Some(ManagerModal::Connecting(st)), Some(p)) if st.server_id == p.server_id
        );
        if self.pending_connect.is_some() && !dialog_attempt_open {
            self.cancel_pending_connect("dialog closed");
        }
        task
    }

    /// Sends each message to the handler of its area.
    fn update_inner(&mut self, msg: Message) -> Task<Message> {
        if !matches!(
            msg,
            Message::Tick | Message::Bus(_) | Message::ClipboardClearDue(_)
        ) {
            self.last_activity = Instant::now();
        }
        match msg {
            Message::UserActivity => Task::none(),
            Message::Tick => self.handle_tick(),
            Message::Bus(ev) => self.handle_bus_event(ev),
            Message::LocalApiStarted(res) => self.on_local_api_started(res),

            // Windows
            Message::WindowCloseRequested(wid) => self.handle_window_close(wid),
            Message::WindowOpened(wid) => self.on_window_opened(wid),
            Message::WindowFocused(wid) => {
                self.focused_window = Some(wid);
                Task::none()
            }
            Message::WindowUnfocused(wid) => {
                if self.focused_window == Some(wid) {
                    self.focused_window = None;
                }
                Task::none()
            }
            Message::WindowDragResize(wid, dir) => window::drag_resize(wid, dir),
            Message::WindowResized(wid, size) => self.on_window_resized(wid, size),
            Message::TitleBar(wid, tmsg) => self.handle_titlebar_msg(wid, tmsg),
            Message::ServerWindow(wid, smsg) => self.handle_server_window_msg(wid, smsg),
            Message::WindowConfirm(wid, choice) => self.handle_window_confirm(wid, choice),

            // App lock
            Message::LockScreen(lmsg) => self.handle_lock_screen_msg(lmsg),
            Message::AppLockChecked(res) => self.handle_app_lock_checked(res),
            Message::AppLockSaved(res) => self.handle_app_lock_saved(res),

            // Overlays and keyboard shortcuts
            Message::TogglePalette => self.toggle_palette(),
            Message::ToggleLogger => self.toggle_logger(),
            Message::GlobalEscape(wid) => self.handle_escape(wid),
            Message::FocusStep(wid, forward) => self.handle_focus_step(wid, forward),
            Message::SaveShortcut(wid) => self.on_save_shortcut(wid),
            Message::PaletteKeyNav(down) => {
                self.handle_palette_nav(down);
                Task::none()
            }
            Message::Palette(pmsg) => self.handle_palette_msg(pmsg),
            Message::Logger(lmsg) => self.handle_logger_msg(lmsg),
            Message::Update(umsg) => self.handle_update_msg(umsg),
            Message::ClipboardClearDue(generation) => self.on_clipboard_clear_due(generation),

            // Main window and its dialogs
            Message::Manager(mmsg) => self.handle_manager_msg(mmsg),
            Message::Modal(mod_msg) => self.handle_modal_msg(mod_msg),
            Message::HostModalAction(tmsg) => self.handle_host_modal_msg(tmsg),
            Message::QuickTerminal(wid, qmsg) => self.handle_quick_terminal_msg(wid, qmsg),

            // Server window pages
            Message::Sidebar(wid, smsg) => self.handle_sidebar_msg(wid, smsg),
            Message::Dashboard(wid, dmsg) => {
                if let Some(srv) = self.server_windows.get_mut(&wid) {
                    match dmsg {
                        DashboardMsg::OpenModal(m) => srv.dashboard.active_modal = Some(m),
                        DashboardMsg::CloseModal => srv.dashboard.active_modal = None,
                    }
                }
                Task::none()
            }
            Message::Terminal(wid, tmsg) => self.handle_terminal_msg(wid, tmsg),
            Message::Sftp(wid, smsg) => self.handle_sftp_msg(wid, smsg),
            Message::Commands(wid, cmsg) => self.handle_commands_msg(wid, cmsg),
            Message::Secrets(wid, smsg) => self.handle_secrets_msg(wid, smsg),
            Message::Tunnels(wid, tmsg) => self.handle_tunnels_msg(wid, tmsg),
            Message::Containers(wid, cmsg) => self.handle_containers_msg(wid, cmsg),
            Message::Vnc(wid, vmsg) => self.handle_vnc_msg(wid, vmsg),

            // Files dragged onto a window, and SFTP file pickers
            Message::FileHovered(wid) => self.on_file_hovered(wid),
            Message::FilesHoveredLeft(wid) => self.on_files_hovered_left(wid),
            Message::FileDropped(wid, path) => self.on_file_dropped(wid, path),
            Message::SftpUploadPicked(wid, paths) => self.on_upload_picked(wid, paths),
            Message::SftpDownloadSavePicked(wid, remote_path, save_opt) => {
                self.on_download_save_picked(wid, remote_path, save_opt)
            }

            // Results of file pickers and background jobs
            Message::IdentityKeyFilePicked(opt) => self.on_identity_key_file_picked(opt),
            Message::ImportHostsSshFilePicked(opt) => self.on_import_hosts_ssh_file_picked(opt),
            Message::ExportSshConfigDone(res) => self.on_export_ssh_config_done(res),
            Message::ImportPuttyFileLoaded(res) => self.on_import_putty_file_loaded(res),
            Message::CloudHostsFetched(res) => self.on_cloud_hosts_fetched(res),
            Message::SyncFolderPicked(opt) => self.on_sync_folder_picked(opt),
            Message::SyncFinished(res) => self.on_sync_finished(res),
            Message::FormPrivateKeyPicked(path_opt) => self.on_form_private_key_picked(path_opt),
            Message::CustomMcpPathPicked(path_opt) => self.on_custom_mcp_path_picked(path_opt),
            Message::ExportFinished(res) => self.on_export_finished(res),
            Message::ImportFileLoaded(res) => self.on_import_file_loaded(res),
            Message::ImportDecoded(res) => self.on_import_decoded(res),
            Message::SshKeyFileLoaded(res) => self.on_ssh_key_file_loaded(res),
            Message::SshKeyStored(res) => self.on_ssh_key_stored(res),
            Message::MobileReleaseFetched(res) => self.on_mobile_release_fetched(res),
            Message::DesktopUpdateChecked { silent, result } => {
                self.on_desktop_update_checked(silent, result)
            }
            Message::SecretsExportDone(wid, res) => self.on_secrets_export_done(wid, res),
            Message::SecretsImportLoaded(wid, res) => self.on_secrets_import_loaded(wid, res),
            Message::SecretsImported(wid, res) => self.on_secrets_imported(wid, res),
        }
    }

    pub(crate) fn with_vault<R>(&self, f: impl FnOnce(&mut VaultManager) -> R) -> R {
        let mut guard = self.vault.lock().expect("Vault mutex poisoned");
        f(&mut guard)
    }

    /// Runs a vault change and reports a failure in the activity log. The caller
    /// shows success only for `Ok`.
    pub(crate) fn vault_write<T>(
        &mut self,
        what: &str,
        f: impl FnOnce(&mut VaultManager) -> anyhow::Result<T>,
    ) -> Result<T, String> {
        let res = self.with_vault(f);
        res.map_err(|e| {
            let msg = format!("Could not {what}: {e:#}");
            log::error!("{msg}");
            self.logger.push(LogLevel::Error, "Vault", msg.clone());
            msg
        })
    }

    /// `user@host:port` as the connection really uses them: what the host
    /// leaves empty comes from its identity and its group.
    pub(crate) fn endpoint(&self, s: &ServerSummary) -> String {
        crate::ui::inherit::endpoint_label(s, &self.groups, &self.identities)
    }

    /// The name the host signs in with.
    pub(crate) fn login_user(&self, s: &ServerSummary) -> String {
        crate::ui::inherit::effective_username(s, &self.groups, &self.identities)
    }

    fn title(&self, id: window::Id) -> String {
        if let Some(srv) = self.server_windows.get(&id) {
            let label = display_server_name(&srv.server);
            format!(
                "Glyph — {label} ({}@{})",
                self.login_user(&srv.server),
                srv.server.host
            )
        } else if let Some(qt) = self.quick_windows.get(&id) {
            qt.title()
        } else {
            "Glyph".to_string()
        }
    }

    fn theme(&self, _id: window::Id) -> Theme {
        glyph_theme()
    }
}

pub(crate) fn display_server_name(srv: &ServerSummary) -> String {
    if srv.name.trim().is_empty() {
        srv.host.clone()
    } else {
        srv.name.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unsaved_editor_text_is_guarded() {
        assert_eq!(editor_guard(None), EditorGuard::Proceed);
        assert_eq!(editor_guard(Some((false, false))), EditorGuard::Proceed);
        assert_eq!(editor_guard(Some((true, false))), EditorGuard::Ask);
        // A running save wins: closing must wait for it, not race it.
        assert_eq!(editor_guard(Some((true, true))), EditorGuard::Busy);
        assert_eq!(editor_guard(Some((false, true))), EditorGuard::Busy);
    }
}
