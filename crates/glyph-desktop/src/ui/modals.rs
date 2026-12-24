use crate::theme::{
    brand_button, danger_button, danger_ghost_button, dark_card, dark_input, dark_pick_list,
    dark_scrollable, ghost_icon_button, modal_backdrop, modal_card, pill_badge, rgba,
    secondary_button, APP_VERSION, BRAND_300, BRAND_400, BRAND_500, DARK_600, DARK_700, DARK_800,
    DARK_900, FONT_MONO, FONT_MONO_BOLD, FONT_MONO_MEDIUM, FONT_UI, FONT_UI_BOLD, FONT_UI_SEMIBOLD,
    GREEN_400, GREEN_500, ORANGE_400, PURPLE_400, RED_400, RED_500, TEXT_DIM, TEXT_LIGHT,
    TEXT_MUTED, TEXT_PRIMARY, TEXT_SECONDARY, YELLOW_400, YELLOW_500,
};
use crate::ui::icons;
use crate::ui::os_logo::os_logo;
use crate::ui::update_modal::{format_bytes, format_speed, AppUpdateState, UpdateStage};
use glyph_core::agent_access::{AgentAccessMode, AgentAccessSettings};
use glyph_core::mcp_config::{
    build_config_snippet, resolve_mcp_binary_path, scan_mcp_clients, McpClientId, McpClientInfo,
    McpClientStatus, McpConfigFormat,
};
use glyph_core::models::{
    describe_export, ExportItem, HighlightRule, HostGroup, IdentitySummary, ImportReport,
    KnownHostEntry, ServerEntry, ServerSummary, SshKeyAlgorithm, SshKeySummary, SyncBackend,
};
use glyph_core::ui_prefs::{read_ui_launch_mode, resolve_cli_binary_path, UiLaunchMode};
use glyph_core::updater::{
    is_newer_version, select_desktop_update_asset, system_package_update_command, UpdateInstallKind,
};
use iced::widget::{
    button, checkbox, column, container, image, mouse_area, pick_list, row, scrollable, space,
    stack, text, text_input,
};
use iced::{alignment, Background, Border, Color, Element, Length};
use qrcode::{Color as QrColor, QrCode};
use std::collections::BTreeSet;
use std::fmt;
use std::path::Path;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerPickOption {
    pub id: String,
    pub label: String,
}

impl fmt::Display for ServerPickOption {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.label)
    }
}

#[derive(Debug, Clone)]
pub struct DeleteConfirmState {
    pub server_id: String,
    pub server_name: String,
    pub host: String,
    /// Hosts and groups that reach their targets through this server as a
    /// jump host, in words; `None` when nothing does.
    pub dependants: Option<String>,
}

/// Why an export password cannot be used yet, or `None` when it can.
pub fn export_password_error(password: &str) -> Option<&'static str> {
    if password.is_empty() {
        Some("Enter a password for the backup file.")
    } else {
        None
    }
}

/// Idle minutes for the app lock: a whole number up to 1440, where 0 means
/// "never lock on idle". Anything else is an error and is not saved as 15.
pub fn parse_idle_minutes(text: &str) -> Result<u32, String> {
    match text.trim().parse::<u32>() {
        Ok(m) if m <= 1440 => Ok(m),
        _ => Err(format!(
            "\"{}\" is not a valid idle time. Enter whole minutes from 0 (off) to 1440.",
            text.trim()
        )),
    }
}

/// A highlight colour as `#rrggbb`, lower case. An empty box means the default.
pub fn parse_hex_colour(text: &str) -> Result<String, String> {
    let t = text.trim();
    if t.is_empty() {
        return Ok("#f87171".to_string());
    }
    let digits = t.strip_prefix('#').unwrap_or(t);
    if digits.len() == 6 && digits.chars().all(|c| c.is_ascii_hexdigit()) {
        Ok(format!("#{}", digits.to_ascii_lowercase()))
    } else {
        Err(format!(
            "\"{t}\" is not a colour. Use six hex digits, for example #f87171."
        ))
    }
}

#[derive(Debug, Clone)]
pub struct ExportModalState {
    pub selected_ids: BTreeSet<String>,
    pub password: String,
    pub show_password: bool,
    pub error: Option<String>,
    pub status: Option<String>,
    pub busy: bool,
    /// What the export would hold for each server; filled in by the app when the dialog
    /// opens.
    pub contents: Vec<ExportItem>,
}

impl ExportModalState {
    pub fn new(servers: &[ServerSummary]) -> Self {
        Self {
            selected_ids: servers.iter().map(|s| s.id.clone()).collect(),
            password: String::new(),
            show_password: false,
            error: None,
            status: None,
            busy: false,
            contents: Vec::new(),
        }
    }
}

#[derive(Debug, Clone)]
pub enum ImportStep {
    UnlockFile,
    SelectServers(Vec<ServerEntry>),
    /// The servers are saved; some of them need attention.
    Finished(ImportReport),
}

#[derive(Debug, Clone)]
pub struct ImportModalState {
    pub file_path: Option<String>,
    pub encrypted_content: Option<String>,
    pub password: String,
    pub show_password: bool,
    pub step: ImportStep,
    pub selected_indices: BTreeSet<usize>,
    pub error: Option<String>,
    pub busy: bool,
}

impl Default for ImportModalState {
    fn default() -> Self {
        Self {
            file_path: None,
            encrypted_content: None,
            password: String::new(),
            show_password: false,
            step: ImportStep::UnlockFile,
            selected_indices: BTreeSet::new(),
            error: None,
            busy: false,
        }
    }
}

#[derive(Debug, Clone)]
pub struct SshKeysModalState {
    pub show_generate: bool,
    pub show_import: bool,
    pub gen_name: String,
    pub gen_algo: SshKeyAlgorithm,
    pub gen_passphrase: String,
    pub show_gen_pass: bool,
    pub imp_name: String,
    pub imp_path: Option<String>,
    pub imp_pem: Option<String>,
    pub imp_passphrase: String,
    pub show_imp_pass: bool,
    pub deploy_key_id: Option<String>,
    pub deploy_server_id: Option<String>,
    pub copied_key_id: Option<String>,
    pub busy: bool,
    pub error: Option<String>,
    pub status: Option<String>,
    /// The key whose delete button was clicked, and the question to show for
    /// it (it names what still uses the key).
    pub confirm_delete: Option<(String, String)>,
}

impl Default for SshKeysModalState {
    fn default() -> Self {
        Self {
            show_generate: false,
            show_import: false,
            gen_name: String::new(),
            gen_algo: SshKeyAlgorithm::Ed25519,
            gen_passphrase: String::new(),
            show_gen_pass: false,
            imp_name: String::new(),
            imp_path: None,
            imp_pem: None,
            imp_passphrase: String::new(),
            show_imp_pass: false,
            deploy_key_id: None,
            deploy_server_id: None,
            copied_key_id: None,
            busy: false,
            error: None,
            status: None,
            confirm_delete: None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct HostKeyPromptUi {
    pub prompt_id: u64,
    pub host: String,
    pub port: u16,
    pub algorithm: String,
    pub fingerprint_sha256: String,
    pub mismatch_expected: Option<String>,
}

/// Questions the server asked during login (one-time code, PAM prompt).
#[derive(Clone)]
pub struct AuthPromptUi {
    pub prompt_id: u64,
    pub name: String,
    pub instructions: String,
    /// Prompt text and whether the answer may be shown while typing.
    pub prompts: Vec<(String, bool)>,
    pub answers: Vec<String>,
}

// Answers can be one-time codes or passwords; keep them out of debug output.
impl fmt::Debug for AuthPromptUi {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AuthPromptUi")
            .field("prompt_id", &self.prompt_id)
            .field("prompts", &self.prompts.len())
            .finish()
    }
}

#[derive(Debug, Clone)]
pub struct ConnectingModalState {
    pub server_id: String,
    pub server_name: String,
    pub host: String,
    pub port: u16,
    pub username: String,
    pub os: Option<String>,
    pub elapsed_ms: u64,
    pub logs: Vec<String>,
    pub host_key_prompt: Option<HostKeyPromptUi>,
    pub auth_prompt: Option<AuthPromptUi>,
    pub error: Option<String>,
    pub blink_on: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingsTab {
    Interface,
    AiAgents,
    Security,
    Sync,
    Mobile,
    Updates,
}

#[derive(Debug, Clone)]
pub struct SettingsModalState {
    pub active_tab: SettingsTab,
    pub encryption_available: bool,
    pub data_dir: String,
    pub api_port: u16,
    pub mcp_token_path: String,
    pub mcp_bin_path: String,
    pub clients: Vec<McpClientInfo>,
    pub expanded_snippet: Option<McpClientId>,
    pub copied_snippet: Option<McpClientId>,
    pub show_custom: bool,
    pub custom_path: String,
    pub custom_format: McpConfigFormat,
    pub custom_key: String,
    pub mcp_status: Option<String>,
    pub mcp_error: Option<String>,
    /// What agents may do through the local API; filled in by the app when the
    /// modal opens.
    pub agent_access: AgentAccessSettings,
    pub agent_access_error: Option<String>,

    // App Lock & Terminal Highlight Rules (Security tab)
    pub lock_enabled: bool,
    pub lock_idle_mins: String,
    pub lock_new_passcode: String,
    pub lock_confirm_passcode: String,
    pub lock_status: Option<String>,
    pub lock_error: Option<String>,
    pub highlight_rules: Vec<HighlightRule>,
    pub new_hl_name: String,
    pub new_hl_pattern: String,
    pub new_hl_color: String,
    pub hl_error: Option<String>,
    /// "Disable lock" was clicked and waits for its confirmation.
    pub confirm_disable_lock: bool,
    /// The trusted host key whose remove button was clicked.
    pub confirm_remove_host: crate::ui::confirm::PendingDelete,
    /// Whether the local API for agents is listening, and why not if it is not.
    pub api_state: Result<(), String>,

    // Encrypted vault sync (Sync tab)
    pub sync_backend: SyncBackend,
    pub sync_folder_path: String,
    pub sync_webdav_url: String,
    pub sync_webdav_user: String,
    pub sync_webdav_pass: String,
    pub sync_passphrase: String,
    pub sync_last_at: Option<String>,
    pub sync_busy: bool,
    pub sync_status: Option<String>,
    pub sync_error: Option<String>,

    // Interface & Launch Mode (Interface tab)
    pub ui_launch_mode: UiLaunchMode,
    pub cli_bin_path: Option<String>,
    pub ui_mode_status: Option<String>,
    pub ui_mode_error: Option<String>,

    // Filled in by the app when the modal opens.
    /// How the vault key is stored on this machine, in words.
    pub key_storage_label: String,
    pub known_hosts_error: Option<String>,
    pub sync_allow_insecure_http: bool,
    pub check_updates_on_startup: bool,
    pub fetch_os_icons: bool,
    pub network_prefs_error: Option<String>,
}

impl SettingsModalState {
    pub fn new(encryption_available: bool, data_dir: String) -> Self {
        let mcp_bin_path = resolve_mcp_binary_path().display().to_string();
        let api_port = crate::app::effective_api_port();
        let mcp_token_path = crate::app::effective_mcp_token_path()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|_| "~/.glyph/mcp_token".to_string());
        Self {
            active_tab: SettingsTab::Interface,
            encryption_available,
            data_dir,
            api_port,
            mcp_token_path,
            mcp_bin_path,
            clients: scan_mcp_clients(),
            expanded_snippet: None,
            copied_snippet: None,
            show_custom: false,
            custom_path: String::new(),
            custom_format: McpConfigFormat::McpServers,
            custom_key: "mcpServers".to_string(),
            mcp_status: None,
            mcp_error: None,
            agent_access: AgentAccessSettings::default(),
            agent_access_error: None,
            lock_enabled: false,
            lock_idle_mins: "15".to_string(),
            lock_new_passcode: String::new(),
            lock_confirm_passcode: String::new(),
            lock_status: None,
            lock_error: None,
            highlight_rules: Vec::new(),
            new_hl_name: String::new(),
            new_hl_pattern: String::new(),
            new_hl_color: "#f87171".to_string(),
            hl_error: None,
            confirm_disable_lock: false,
            confirm_remove_host: Default::default(),
            api_state: Ok(()),
            sync_backend: SyncBackend::None,
            sync_folder_path: String::new(),
            sync_webdav_url: String::new(),
            sync_webdav_user: String::new(),
            sync_webdav_pass: String::new(),
            sync_passphrase: String::new(),
            sync_last_at: None,
            sync_busy: false,
            sync_status: None,
            sync_error: None,
            ui_launch_mode: read_ui_launch_mode(),
            cli_bin_path: resolve_cli_binary_path().map(|p| p.display().to_string()),
            ui_mode_status: None,
            ui_mode_error: None,
            key_storage_label: String::new(),
            known_hosts_error: None,
            sync_allow_insecure_http: false,
            check_updates_on_startup: true,
            fetch_os_icons: true,
            network_prefs_error: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MobileQrMode {
    DirectApk,
    GithubPage,
}

#[derive(Debug, Clone)]
pub struct MobileModalState {
    pub qr_mode: MobileQrMode,
    pub loading: bool,
    pub latest_version: Option<String>,
    pub direct_apk_url: Option<String>,
    pub page_url: String,
    pub qr_url: String,
    pub qr_handle: Option<image::Handle>,
    pub copied: bool,
    pub error: Option<String>,
}

impl Default for MobileModalState {
    fn default() -> Self {
        let default_url = "https://github.com/TheLunatic1/glyph-app/releases/latest".to_string();
        let qr_handle = generate_qr_handle(&default_url);
        Self {
            qr_mode: MobileQrMode::DirectApk,
            loading: true,
            latest_version: None,
            direct_apk_url: None,
            page_url: default_url.clone(),
            qr_url: default_url,
            qr_handle,
            copied: false,
            error: None,
        }
    }
}

impl MobileModalState {
    pub fn active_url(&self) -> &str {
        match self.qr_mode {
            MobileQrMode::DirectApk => self
                .direct_apk_url
                .as_deref()
                .unwrap_or(self.page_url.as_str()),
            MobileQrMode::GithubPage => self.page_url.as_str(),
        }
    }

    pub fn refresh_qr(&mut self) {
        let target = self.active_url().to_string();
        self.qr_handle = generate_qr_handle(&target);
        self.qr_url = target;
    }
}

pub fn generate_qr_handle(url: &str) -> Option<image::Handle> {
    let code = QrCode::new(url.as_bytes()).ok()?;
    let w = code.width();
    let colors = code.into_colors();
    let quiet = 4usize;
    let total = w + quiet * 2;
    let scale = (224 / total).max(3);
    let px = (total * scale) as u32;
    let mut rgba = Vec::with_capacity((px * px * 4) as usize);

    for py in 0..(total * scale) {
        let my = py / scale;
        for px_x in 0..(total * scale) {
            let mx = px_x / scale;
            let is_dark = if mx >= quiet && mx < quiet + w && my >= quiet && my < quiet + w {
                colors[(my - quiet) * w + (mx - quiet)] == QrColor::Dark
            } else {
                false
            };
            if is_dark {
                // #0f172a
                rgba.extend_from_slice(&[15, 23, 42, 255]);
            } else {
                // #ffffff
                rgba.extend_from_slice(&[255, 255, 255, 255]);
            }
        }
    }

    Some(image::Handle::from_rgba(px, px, rgba))
}

#[derive(Debug, Clone)]
pub enum ManagerModal {
    DeleteConfirm(DeleteConfirmState),
    Export(ExportModalState),
    Import(ImportModalState),
    SshKeys(SshKeysModalState),
    Connecting(ConnectingModalState),
    Settings(Box<SettingsModalState>),
    Mobile(MobileModalState),
}

impl ManagerModal {
    /// Empties every password, passphrase and key typed into the dialog. Run
    /// when the app locks, so that what was typed does not sit in a dialog
    /// behind the lock screen. (The text is dropped, not overwritten in
    /// memory.)
    pub fn scrub_secrets(&mut self) {
        match self {
            Self::Export(st) => {
                st.password = String::new();
                st.show_password = false;
            }
            Self::Import(st) => {
                st.password = String::new();
                st.show_password = false;
            }
            Self::SshKeys(st) => {
                st.gen_passphrase = String::new();
                st.imp_passphrase = String::new();
                st.imp_pem = None;
                st.imp_path = None;
                st.show_gen_pass = false;
                st.show_imp_pass = false;
            }
            Self::Connecting(st) => st.auth_prompt = None,
            Self::Settings(st) => {
                st.lock_new_passcode = String::new();
                st.lock_confirm_passcode = String::new();
                st.sync_webdav_pass = String::new();
                st.sync_passphrase = String::new();
            }
            Self::DeleteConfirm(_) | Self::Mobile(_) => {}
        }
    }

    /// Escape: drops a pending "are you sure?" row. False when none was open,
    /// in which case Escape closes the dialog.
    pub fn cancel_pending_confirm(&mut self) -> bool {
        match self {
            Self::SshKeys(st) => st.confirm_delete.take().is_some(),
            Self::Settings(st) => {
                let lock = std::mem::take(&mut st.confirm_disable_lock);
                let host = st.confirm_remove_host.cancel();
                lock || host
            }
            _ => false,
        }
    }
}

#[derive(Debug, Clone)]
pub enum ModalMsg {
    Close,
    Noop,

    // Delete confirmation
    ConfirmDelete(String),

    // Export
    ExportToggleServer(String, bool),
    ExportSelectAll,
    ExportDeselectAll,
    ExportPasswordChanged(String),
    ExportToggleShowPassword,
    ExportSubmit,

    // Import
    ImportBrowseFile,
    ImportPasswordChanged(String),
    ImportToggleShowPassword,
    ImportDecryptSubmit,
    ImportBackToUnlock,
    ImportToggleServer(usize, bool),
    ImportSelectAll,
    ImportDeselectAll,
    ImportConfirmSubmit,

    // SSH Key Vault
    SshKeyToggleGenerate,
    SshKeyToggleImport,
    SshKeyGenName(String),
    SshKeyGenAlgo(SshKeyAlgorithm),
    SshKeyGenPass(String),
    SshKeyGenToggleShowPass,
    SshKeyGenSubmit,
    SshKeyImpName(String),
    SshKeyImpBrowseFile,
    SshKeyImpPass(String),
    SshKeyImpToggleShowPass,
    SshKeyImpSubmit,
    SshKeyCopyPublic(String),
    SshKeyToggleDeploy(String),
    SshKeySelectDeployServer(ServerPickOption),
    SshKeyDeploySubmit,
    /// First click on a key's delete button: show the question.
    SshKeyAskDelete(String),
    /// "Delete" in the question.
    SshKeyDelete(String),
    /// Cancel in any "are you sure?" row of a dialog.
    CancelConfirm,
    /// First click on a trusted host key's remove button.
    AskRemoveKnownHost(String),
    /// First click on Disable Lock.
    AskDisableAppLock,

    // Connecting + TOFU
    RespondHostKey(u64, bool),
    AuthPromptInput(usize, String),
    /// Prompt id, and whether to send the answers (false cancels the login).
    RespondAuthPrompt(u64, bool),
    ConnectingRetry,

    // Settings
    SelectSettingsTab(SettingsTab),
    SetUiLaunchMode(UiLaunchMode),
    CheckUpdatesOnStartupToggled(bool),
    FetchOsIconsToggled(bool),
    LaunchTerminalTuiNow,
    RemoveKnownHost(String),
    RefreshMcpClients,
    AutoInstallMcp(McpClientId),
    AgentAccessModeChanged(AgentAccessMode),
    AgentAutoTrustHostKeysToggled(bool),
    AgentWideRemoteTunnelsToggled(bool),
    ToggleMcpSnippet(McpClientId),
    CopyMcpSnippet(McpClientId),
    ToggleCustomMcp,
    CustomMcpPathChanged(String),
    BrowseCustomMcpPath,
    CustomMcpFormatChanged(McpConfigFormat),
    CustomMcpKeyChanged(String),
    WriteCustomMcp,
    OpenMobileFromSettings,
    CheckUpdates,
    OpenUpdateModal,
    StartUpdateDownload,
    InstallDownloadedUpdate,
    OpenUpdateReleaseUrl(String),

    // Security -> App Lock & Highlights
    LockPasscodeInput(String),
    LockConfirmInput(String),
    LockTimeoutInput(String),
    SaveAppLock,
    UpdateLockTimeout,
    DisableAppLock,
    LockNow,
    ToggleHighlightRule(String),
    NewHlName(String),
    NewHlPattern(String),
    NewHlColor(String),
    AddHighlightRule,
    DeleteHighlightRule(String),

    // Sync tab
    SyncSelectBackend(SyncBackend),
    SyncFolderInput(String),
    SyncBrowseFolder,
    SyncWebdavUrl(String),
    SyncWebdavUser(String),
    SyncWebdavPass(String),
    SyncPassphrase(String),
    SyncAllowInsecureHttpToggled(bool),
    SyncSaveConfig,
    SyncRunNow,

    // Mobile APK QR Modal
    SelectMobileQrMode(MobileQrMode),
    CopyMobileUrl,
    OpenMobileUrl,
}

pub fn view<'a>(
    modal: &'a ManagerModal,
    servers: &'a [ServerSummary],
    groups: &'a [HostGroup],
    identities: &'a [IdentitySummary],
    ssh_keys: &'a [SshKeySummary],
    known_hosts: &'a [KnownHostEntry],
    updater: &'a AppUpdateState,
) -> Element<'a, ModalMsg> {
    let dialog: Element<'a, ModalMsg> = match modal {
        ManagerModal::DeleteConfirm(st) => view_delete(st),
        ManagerModal::Export(st) => view_export(st, servers, groups, identities),
        ManagerModal::Import(st) => view_import(st),
        ManagerModal::SshKeys(st) => view_ssh_keys(st, servers, groups, identities, ssh_keys),
        ManagerModal::Connecting(st) => view_connecting(st),
        ManagerModal::Settings(st) => view_settings(st, known_hosts, updater),
        ManagerModal::Mobile(st) => view_mobile(st),
    };

    let backdrop = mouse_area(
        container(space().width(Length::Fill).height(Length::Fill))
            .width(Length::Fill)
            .height(Length::Fill)
            .style(modal_backdrop),
    )
    .on_press(ModalMsg::Close);

    // Prevent clicks inside modal card from bubbling to backdrop close
    let centered_dialog = container(mouse_area(dialog).on_press(ModalMsg::Noop))
        .width(Length::Fill)
        .height(Length::Fill)
        .align_x(alignment::Horizontal::Center)
        .align_y(alignment::Vertical::Center)
        .padding(24);

    stack![backdrop, centered_dialog]
        .width(Length::Fill)
        .height(Length::Fill)
        .into()
}

fn view_delete<'a>(st: &'a DeleteConfirmState) -> Element<'a, ModalMsg> {
    let header = row![
        container(icons::alert_triangle(22.0, RED_400))
            .padding(10)
            .style(|_| container::Style {
                background: Some(Background::Color(rgba(RED_500, 0.14))),
                border: Border {
                    color: rgba(RED_500, 0.3),
                    width: 1.0,
                    radius: 10.0.into(),
                },
                snap: true,
                ..Default::default()
            }),
        column![
            text("Delete Server")
                .size(18)
                .font(FONT_UI_BOLD)
                .color(TEXT_PRIMARY),
            text(format!("{} ({})", st.server_name, st.host))
                .size(12)
                .color(TEXT_SECONDARY),
        ]
        .spacing(2),
        space().width(Length::Fill),
        button(icons::x_close(16.0, TEXT_SECONDARY))
            .padding(6)
            .style(ghost_icon_button)
            .on_press(ModalMsg::Close),
    ]
    .spacing(12)
    .align_y(alignment::Vertical::Center);

    let body = text(format!(
        "Are you sure you want to permanently remove \"{}\" from your saved servers? Any stored credentials, secrets, and custom snippets for this server will also be removed.",
        st.server_name
    ))
    .size(13)
    .color(TEXT_LIGHT);
    let mut body = column![body].spacing(10);
    if let Some(deps) = &st.dependants {
        body = body.push(
            text(format!(
                "{deps} connect through this server as a jump host. They will lose that setting and connect directly afterwards, which may not work."
            ))
            .size(12)
            .color(YELLOW_400),
        );
    }

    let actions = row![
        space().width(Length::Fill),
        button(text("Cancel").size(13).color(TEXT_LIGHT))
            .padding([8, 16])
            .style(secondary_button)
            .on_press(ModalMsg::Close),
        button(
            row![
                icons::trash(14.0, Color::WHITE),
                text("Delete Server")
                    .size(13)
                    .font(FONT_UI_SEMIBOLD)
                    .color(Color::WHITE),
            ]
            .spacing(6)
            .align_y(alignment::Vertical::Center)
        )
        .padding([8, 16])
        .style(danger_button)
        .on_press(ModalMsg::ConfirmDelete(st.server_id.clone())),
    ]
    .spacing(10);

    container(column![header, body, actions].spacing(18))
        .width(Length::Fixed(460.0))
        .padding(24)
        .style(modal_card)
        .into()
}

fn view_export<'a>(
    st: &'a ExportModalState,
    servers: &'a [ServerSummary],
    groups: &'a [HostGroup],
    identities: &'a [IdentitySummary],
) -> Element<'a, ModalMsg> {
    let header = row![
        container(icons::download(18.0, BRAND_400))
            .padding(9)
            .style(|_| container::Style {
                background: Some(Background::Color(rgba(BRAND_500, 0.14))),
                border: Border {
                    color: rgba(BRAND_500, 0.3),
                    width: 1.0,
                    radius: 10.0.into(),
                },
                snap: true,
                ..Default::default()
            }),
        column![
            text("Export Servers (.glyph)")
                .size(17)
                .font(FONT_UI_BOLD)
                .color(TEXT_PRIMARY),
            text("AES-256-GCM + scrypt · Compatible with Glyph v2 & Mobile")
                .size(11)
                .color(TEXT_SECONDARY),
        ]
        .spacing(2),
        space().width(Length::Fill),
        button(icons::x_close(16.0, TEXT_SECONDARY))
            .padding(6)
            .style(ghost_icon_button)
            .on_press(ModalMsg::Close),
    ]
    .spacing(12)
    .align_y(alignment::Vertical::Center);

    let sel_bar = row![
        text(format!(
            "Select Servers ({} / {})",
            st.selected_ids.len(),
            servers.len()
        ))
        .size(12)
        .font(FONT_MONO_BOLD)
        .color(TEXT_LIGHT),
        space().width(Length::Fill),
        button(text("Select All").size(11).color(BRAND_400))
            .padding([3, 8])
            .style(ghost_icon_button)
            .on_press(ModalMsg::ExportSelectAll),
        button(text("Deselect All").size(11).color(TEXT_SECONDARY))
            .padding([3, 8])
            .style(ghost_icon_button)
            .on_press(ModalMsg::ExportDeselectAll),
    ]
    .spacing(8)
    .align_y(alignment::Vertical::Center);

    let mut list_col = column![].spacing(6);
    if servers.is_empty() {
        list_col = list_col.push(
            text("No servers saved in your vault yet.")
                .size(12)
                .color(TEXT_MUTED),
        );
    } else {
        for s in servers {
            let checked = st.selected_ids.contains(&s.id);
            let sid = s.id.clone();
            let title = if s.name.is_empty() { &s.host } else { &s.name };
            let label = format!(
                "{}  ({})",
                title,
                crate::ui::inherit::endpoint_label(s, groups, identities)
            );
            list_col = list_col.push(
                container(
                    checkbox(checked)
                        .label(label)
                        .size(16.0)
                        .text_size(12.0)
                        .on_toggle(move |v| ModalMsg::ExportToggleServer(sid.clone(), v)),
                )
                .width(Length::Fill)
                .padding([8, 10])
                .style(move |_| container::Style {
                    background: Some(Background::Color(if checked {
                        rgba(BRAND_500, 0.1)
                    } else {
                        DARK_800
                    })),
                    border: Border {
                        color: if checked {
                            rgba(BRAND_500, 0.35)
                        } else {
                            DARK_700
                        },
                        width: 1.0,
                        radius: 8.0.into(),
                    },
                    snap: true,
                    ..Default::default()
                }),
            );
        }
    }

    let list_scroll = container(
        scrollable(list_col)
            .height(Length::Fixed(185.0))
            .style(dark_scrollable),
    )
    .padding(8)
    .style(|_| container::Style {
        background: Some(Background::Color(DARK_900)),
        border: Border {
            color: DARK_700,
            width: 1.0,
            radius: 10.0.into(),
        },
        snap: true,
        ..Default::default()
    });

    let pw_section = column![
        text("Master Encryption Password")
            .size(12)
            .font(FONT_MONO_BOLD)
            .color(TEXT_LIGHT),
        row![
            text_input(
                "Enter strong passphrase to lock .glyph file...",
                &st.password
            )
            .secure(!st.show_password)
            .size(13)
            .padding([9, 12])
            .style(dark_input)
            .on_input(ModalMsg::ExportPasswordChanged),
            button(if st.show_password {
                icons::eye_off(16.0, TEXT_SECONDARY)
            } else {
                icons::eye(16.0, TEXT_SECONDARY)
            })
            .padding([8, 10])
            .style(secondary_button)
            .on_press(ModalMsg::ExportToggleShowPassword),
        ]
        .spacing(8)
        .align_y(alignment::Vertical::Center),
        text("There is no way to recover the backup if this password is lost.")
            .size(11)
            .color(TEXT_MUTED),
    ]
    .spacing(6);

    let pw_problem = export_password_error(&st.password);
    let mut content = column![header, sel_bar, list_scroll].spacing(14);
    let selected: Vec<&ExportItem> = st
        .contents
        .iter()
        .filter(|i| st.selected_ids.contains(&i.server_id))
        .collect();
    let notes = describe_export(&selected);
    if !notes.is_empty() {
        let mut lines = column![].spacing(6).width(Length::Fill);
        for note in notes {
            lines = lines.push(text(note).size(12).color(YELLOW_400));
        }
        content = content.push(notes_box(lines.into(), 110.0));
    }
    content = content.push(pw_section);
    if let Some(err) = &st.error {
        content = content.push(error_banner(err));
    }
    if let Some(ok) = &st.status {
        content = content.push(success_banner(ok));
    }

    let can_export = !st.busy && !st.selected_ids.is_empty() && pw_problem.is_none();
    let export_btn = button(
        row![
            icons::download(14.0, Color::WHITE),
            text(if st.busy {
                "Exporting..."
            } else {
                "Export (.glyph)"
            })
            .size(13)
            .font(FONT_MONO_BOLD)
            .color(Color::WHITE),
        ]
        .spacing(6)
        .align_y(alignment::Vertical::Center),
    )
    .padding([9, 16])
    .style(brand_button);
    let export_btn = if can_export {
        export_btn.on_press(ModalMsg::ExportSubmit)
    } else {
        export_btn
    };

    content = content.push(
        row![
            space().width(Length::Fill),
            button(text("Cancel").size(13).color(TEXT_LIGHT))
                .padding([9, 16])
                .style(secondary_button)
                .on_press(ModalMsg::Close),
            export_btn,
        ]
        .spacing(10),
    );

    container(content)
        .width(Length::Fixed(520.0))
        .padding(24)
        .style(modal_card)
        .into()
}

fn view_import<'a>(st: &'a ImportModalState) -> Element<'a, ModalMsg> {
    let header = row![
        container(icons::upload(18.0, BRAND_400))
            .padding(9)
            .style(|_| container::Style {
                background: Some(Background::Color(rgba(BRAND_500, 0.14))),
                border: Border {
                    color: rgba(BRAND_500, 0.3),
                    width: 1.0,
                    radius: 10.0.into(),
                },
                snap: true,
                ..Default::default()
            }),
        column![
            text("Import Servers (.glyph)")
                .size(17)
                .font(FONT_UI_BOLD)
                .color(TEXT_PRIMARY),
            text("Restore servers exported from Glyph Desktop or Mobile")
                .size(11)
                .color(TEXT_SECONDARY),
        ]
        .spacing(2),
        space().width(Length::Fill),
        button(icons::x_close(16.0, TEXT_SECONDARY))
            .padding(6)
            .style(ghost_icon_button)
            .on_press(ModalMsg::Close),
    ]
    .spacing(12)
    .align_y(alignment::Vertical::Center);

    let mut content = column![header].spacing(14);

    match &st.step {
        ImportStep::UnlockFile => {
            let file_label = st
                .file_path
                .as_deref()
                .and_then(|p| std::path::Path::new(p).file_name())
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_else(|| "No .glyph file chosen".to_string());

            let file_picker = row![
                container(text(file_label).size(12).color(if st.file_path.is_some() {
                    TEXT_PRIMARY
                } else {
                    TEXT_MUTED
                }))
                .width(Length::Fill)
                .padding([9, 12])
                .style(dark_card),
                button(text("Choose .glyph File...").size(12).color(TEXT_LIGHT))
                    .padding([9, 14])
                    .style(secondary_button)
                    .on_press(ModalMsg::ImportBrowseFile),
            ]
            .spacing(8)
            .align_y(alignment::Vertical::Center);

            let pw_row = row![
                text_input("Enter backup master password...", &st.password)
                    .secure(!st.show_password)
                    .size(13)
                    .padding([9, 12])
                    .style(dark_input)
                    .on_input(ModalMsg::ImportPasswordChanged)
                    .on_submit(ModalMsg::ImportDecryptSubmit),
                button(if st.show_password {
                    icons::eye_off(16.0, TEXT_SECONDARY)
                } else {
                    icons::eye(16.0, TEXT_SECONDARY)
                })
                .padding([8, 10])
                .style(secondary_button)
                .on_press(ModalMsg::ImportToggleShowPassword),
            ]
            .spacing(8);

            content = content
                .push(
                    text("Backup File")
                        .size(12)
                        .font(FONT_MONO_BOLD)
                        .color(TEXT_LIGHT),
                )
                .push(file_picker)
                .push(
                    text("Master Decryption Password")
                        .size(12)
                        .font(FONT_MONO_BOLD)
                        .color(TEXT_LIGHT),
                )
                .push(pw_row);

            if st.busy {
                // Progress, not a failure: it does not go in the red box.
                content = content.push(
                    text("Decrypting the backup. This takes a few seconds.")
                        .size(12)
                        .color(TEXT_SECONDARY),
                );
            } else if let Some(err) = &st.error {
                content = content.push(error_banner(err));
            }

            let can_decrypt = !st.busy && st.encrypted_content.is_some() && !st.password.is_empty();
            let next_btn = button(
                text(if st.busy {
                    "Decrypting..."
                } else {
                    "Decrypt & Preview"
                })
                .size(13)
                .font(FONT_MONO_BOLD)
                .color(Color::WHITE),
            )
            .padding([9, 16])
            .style(brand_button);
            let next_btn = if can_decrypt {
                next_btn.on_press(ModalMsg::ImportDecryptSubmit)
            } else {
                next_btn
            };

            content = content.push(
                row![
                    space().width(Length::Fill),
                    button(text("Cancel").size(13).color(TEXT_LIGHT))
                        .padding([9, 16])
                        .style(secondary_button)
                        .on_press(ModalMsg::Close),
                    next_btn,
                ]
                .spacing(10),
            );
        }
        ImportStep::SelectServers(list) => {
            let sel_bar = row![
                text(format!(
                    "Select Servers to Import ({} / {})",
                    st.selected_indices.len(),
                    list.len()
                ))
                .size(12)
                .font(FONT_MONO_BOLD)
                .color(TEXT_LIGHT),
                space().width(Length::Fill),
                button(text("Select All").size(11).color(BRAND_400))
                    .padding([3, 8])
                    .style(ghost_icon_button)
                    .on_press(ModalMsg::ImportSelectAll),
                button(text("Deselect All").size(11).color(TEXT_SECONDARY))
                    .padding([3, 8])
                    .style(ghost_icon_button)
                    .on_press(ModalMsg::ImportDeselectAll),
            ]
            .spacing(8)
            .align_y(alignment::Vertical::Center);

            let mut list_col = column![].spacing(6);
            for (idx, srv) in list.iter().enumerate() {
                let checked = st.selected_indices.contains(&idx);
                let title = if srv.name.is_empty() {
                    &srv.host
                } else {
                    &srv.name
                };
                let label = format!("{}  ({}@{}:{})", title, srv.username, srv.host, srv.port);
                list_col = list_col.push(
                    container(
                        checkbox(checked)
                            .label(label)
                            .size(16.0)
                            .text_size(12.0)
                            .on_toggle(move |v| ModalMsg::ImportToggleServer(idx, v)),
                    )
                    .width(Length::Fill)
                    .padding([8, 10])
                    .style(move |_| container::Style {
                        background: Some(Background::Color(if checked {
                            rgba(BRAND_500, 0.1)
                        } else {
                            DARK_800
                        })),
                        border: Border {
                            color: if checked {
                                rgba(BRAND_500, 0.35)
                            } else {
                                DARK_700
                            },
                            width: 1.0,
                            radius: 8.0.into(),
                        },
                        snap: true,
                        ..Default::default()
                    }),
                );
            }

            let list_scroll = container(
                scrollable(list_col)
                    .height(Length::Fixed(220.0))
                    .style(dark_scrollable),
            )
            .padding(8)
            .style(|_| container::Style {
                background: Some(Background::Color(DARK_900)),
                border: Border {
                    color: DARK_700,
                    width: 1.0,
                    radius: 10.0.into(),
                },
                snap: true,
                ..Default::default()
            });

            content = content.push(sel_bar).push(list_scroll);
            if let Some(err) = &st.error {
                content = content.push(error_banner(err));
            }

            let count = st.selected_indices.len();
            let import_btn = button(
                text(format!("Import ({count})"))
                    .size(13)
                    .font(FONT_MONO_BOLD)
                    .color(Color::WHITE),
            )
            .padding([9, 16])
            .style(brand_button);
            let import_btn = if count > 0 && !st.busy {
                import_btn.on_press(ModalMsg::ImportConfirmSubmit)
            } else {
                import_btn
            };

            content = content.push(
                row![
                    button(text("← Back").size(13).color(TEXT_LIGHT))
                        .padding([9, 14])
                        .style(secondary_button)
                        .on_press(ModalMsg::ImportBackToUnlock),
                    space().width(Length::Fill),
                    button(text("Cancel").size(13).color(TEXT_LIGHT))
                        .padding([9, 16])
                        .style(secondary_button)
                        .on_press(ModalMsg::Close),
                    import_btn,
                ]
                .spacing(10),
            );
        }
        ImportStep::Finished(report) => {
            let mut lines = column![].spacing(10).width(Length::Fill);
            for server in &report.missing {
                let mut entry = column![text(&server.name)
                    .size(13)
                    .font(FONT_UI_BOLD)
                    .color(TEXT_PRIMARY)]
                .spacing(3);
                for note in &server.notes {
                    entry = entry.push(text(note).size(12).color(TEXT_LIGHT));
                }
                lines = lines.push(entry);
            }
            content = content
                .push(
                    text(format!(
                        "Imported {} server(s). {} of them need your attention:",
                        report.added,
                        report.missing.len()
                    ))
                    .size(13)
                    .color(TEXT_LIGHT),
                )
                .push(notes_box(lines.into(), 300.0))
                .push(row![
                    space().width(Length::Fill),
                    button(
                        text("Done")
                            .size(13)
                            .font(FONT_MONO_BOLD)
                            .color(Color::WHITE)
                    )
                    .padding([9, 16])
                    .style(brand_button)
                    .on_press(ModalMsg::Close),
                ]);
        }
    }

    container(content)
        .width(Length::Fixed(520.0))
        .padding(24)
        .style(modal_card)
        .into()
}

fn view_ssh_keys<'a>(
    st: &'a SshKeysModalState,
    servers: &'a [ServerSummary],
    groups: &'a [HostGroup],
    identities: &'a [IdentitySummary],
    ssh_keys: &'a [SshKeySummary],
) -> Element<'a, ModalMsg> {
    let header = row![
        container(icons::key(18.0, BRAND_400))
            .padding(9)
            .style(|_| container::Style {
                background: Some(Background::Color(rgba(BRAND_500, 0.14))),
                border: Border {
                    color: rgba(BRAND_500, 0.3),
                    width: 1.0,
                    radius: 10.0.into(),
                },
                snap: true,
                ..Default::default()
            }),
        column![
            text("SSH Key Vault")
                .size(18)
                .font(FONT_UI_BOLD)
                .color(TEXT_PRIMARY),
            text("Generate, import, copy public keys, and 1-click deploy to servers")
                .size(11)
                .color(TEXT_SECONDARY),
        ]
        .spacing(2),
        space().width(Length::Fill),
        button(
            row![
                icons::plus(13.0, Color::WHITE),
                text("Generate Key")
                    .size(12)
                    .font(FONT_UI_SEMIBOLD)
                    .color(Color::WHITE),
            ]
            .spacing(5)
            .align_y(alignment::Vertical::Center)
        )
        .padding([7, 12])
        .style(brand_button)
        .on_press(ModalMsg::SshKeyToggleGenerate),
        button(
            row![
                icons::upload(13.0, TEXT_LIGHT),
                text("Import Key").size(12).color(TEXT_LIGHT),
            ]
            .spacing(5)
            .align_y(alignment::Vertical::Center)
        )
        .padding([7, 12])
        .style(secondary_button)
        .on_press(ModalMsg::SshKeyToggleImport),
        button(icons::x_close(16.0, TEXT_SECONDARY))
            .padding(6)
            .style(ghost_icon_button)
            .on_press(ModalMsg::Close),
    ]
    .spacing(10)
    .align_y(alignment::Vertical::Center);

    let mut content = column![header].spacing(14);

    if st.show_generate {
        const ALGOS: [SshKeyAlgorithm; 3] = [
            SshKeyAlgorithm::Ed25519,
            SshKeyAlgorithm::Rsa4096,
            SshKeyAlgorithm::EcdsaP256,
        ];
        let gen_form = container(
            column![
                text("Generate New SSH Keypair")
                    .size(13)
                    .font(FONT_MONO_BOLD)
                    .color(BRAND_300),
                row![
                    text_input("Key label (e.g. prod-ed25519)", &st.gen_name)
                        .size(12)
                        .padding([8, 10])
                        .style(dark_input)
                        .on_input(ModalMsg::SshKeyGenName),
                    pick_list(ALGOS.as_slice(), Some(st.gen_algo), ModalMsg::SshKeyGenAlgo)
                        .padding([7, 10])
                        .text_size(12)
                        .style(dark_pick_list),
                ]
                .spacing(8),
                row![
                    text_input(
                        "Optional passphrase (leave empty for passwordless)",
                        &st.gen_passphrase
                    )
                    .secure(!st.show_gen_pass)
                    .size(12)
                    .padding([8, 10])
                    .style(dark_input)
                    .on_input(ModalMsg::SshKeyGenPass),
                    button(if st.show_gen_pass {
                        icons::eye_off(15.0, TEXT_SECONDARY)
                    } else {
                        icons::eye(15.0, TEXT_SECONDARY)
                    })
                    .padding([7, 9])
                    .style(secondary_button)
                    .on_press(ModalMsg::SshKeyGenToggleShowPass),
                    button(
                        text(if st.busy {
                            "Generating..."
                        } else {
                            "Generate & Save"
                        })
                        .size(12)
                        .font(FONT_MONO_BOLD)
                        .color(Color::WHITE)
                    )
                    .padding([8, 14])
                    .style(brand_button)
                    .on_press_maybe((!st.busy).then_some(ModalMsg::SshKeyGenSubmit)),
                ]
                .spacing(8)
                .align_y(alignment::Vertical::Center),
            ]
            .spacing(10),
        )
        .padding(14)
        .style(|_| container::Style {
            background: Some(Background::Color(rgba(BRAND_500, 0.06))),
            border: Border {
                color: rgba(BRAND_500, 0.35),
                width: 1.0,
                radius: 10.0.into(),
            },
            snap: true,
            ..Default::default()
        });
        content = content.push(gen_form);
    }

    if st.show_import {
        let imp_file_label = st
            .imp_path
            .as_deref()
            .and_then(|p| std::path::Path::new(p).file_name())
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| "Select OpenSSH private key (id_ed25519 / id_rsa)...".into());
        let imp_form = container(
            column![
                text("Import Existing OpenSSH Private Key")
                    .size(13)
                    .font(FONT_MONO_BOLD)
                    .color(BRAND_300),
                row![
                    text_input("Key label (e.g. legacy-ops)", &st.imp_name)
                        .size(12)
                        .padding([8, 10])
                        .style(dark_input)
                        .on_input(ModalMsg::SshKeyImpName),
                    button(text(imp_file_label).size(12).color(TEXT_LIGHT))
                        .padding([8, 12])
                        .style(secondary_button)
                        .on_press(ModalMsg::SshKeyImpBrowseFile),
                ]
                .spacing(8)
                .align_y(alignment::Vertical::Center),
                row![
                    text_input("Key passphrase (if encrypted)", &st.imp_passphrase)
                        .secure(!st.show_imp_pass)
                        .size(12)
                        .padding([8, 10])
                        .style(dark_input)
                        .on_input(ModalMsg::SshKeyImpPass),
                    button(if st.show_imp_pass {
                        icons::eye_off(15.0, TEXT_SECONDARY)
                    } else {
                        icons::eye(15.0, TEXT_SECONDARY)
                    })
                    .padding([7, 9])
                    .style(secondary_button)
                    .on_press(ModalMsg::SshKeyImpToggleShowPass),
                    button(
                        text(if st.busy {
                            "Importing..."
                        } else {
                            "Import Key"
                        })
                        .size(12)
                        .font(FONT_MONO_BOLD)
                        .color(Color::WHITE)
                    )
                    .padding([8, 14])
                    .style(brand_button)
                    .on_press_maybe((!st.busy).then_some(ModalMsg::SshKeyImpSubmit)),
                ]
                .spacing(8)
                .align_y(alignment::Vertical::Center),
            ]
            .spacing(10),
        )
        .padding(14)
        .style(dark_card);
        content = content.push(imp_form);
    }

    if let Some(err) = &st.error {
        content = content.push(error_banner(err));
    }
    if let Some(ok) = &st.status {
        content = content.push(success_banner(ok));
    }

    let server_options: Vec<ServerPickOption> = servers
        .iter()
        .map(|s| ServerPickOption {
            id: s.id.clone(),
            label: format!(
                "{} ({})",
                if s.name.is_empty() { &s.host } else { &s.name },
                crate::ui::inherit::endpoint_label(s, groups, identities)
            ),
        })
        .collect();

    let mut keys_col = column![].spacing(10);
    if ssh_keys.is_empty() {
        keys_col = keys_col.push(
            container(
                column![
                    icons::key(28.0, TEXT_DIM),
                    text("No SSH keys stored in your encrypted vault yet.")
                        .size(13)
                        .color(TEXT_SECONDARY),
                    text(
                        "Click \"+ Generate Key\" to create an Ed25519 / RSA-4096 / ECDSA keypair."
                    )
                    .size(11)
                    .color(TEXT_MUTED),
                ]
                .spacing(6)
                .align_x(alignment::Horizontal::Center),
            )
            .width(Length::Fill)
            .padding(28)
            .align_x(alignment::Horizontal::Center)
            .style(dark_card),
        );
    } else {
        for k in ssh_keys {
            let copied = st.copied_key_id.as_deref() == Some(k.id.as_str());
            let deploying_this = st.deploy_key_id.as_deref() == Some(k.id.as_str());
            let kid_copy = k.id.clone();
            let kid_deploy = k.id.clone();
            let kid_del = k.id.clone();

            let mut card_col = column![
                row![
                    text(&k.name)
                        .size(14)
                        .font(FONT_MONO_BOLD)
                        .color(TEXT_PRIMARY),
                    container(
                        text(&k.algorithm)
                            .size(10)
                            .font(FONT_MONO_BOLD)
                            .color(BRAND_300)
                    )
                    .padding([2, 8])
                    .style(pill_badge(
                        rgba(BRAND_500, 0.14),
                        rgba(BRAND_500, 0.35),
                        BRAND_300
                    )),
                    if k.has_passphrase {
                        Element::from(
                            container(text("LOCKED").size(10).color(YELLOW_400))
                                .padding([2, 8])
                                .style(pill_badge(
                                    rgba(YELLOW_500, 0.14),
                                    rgba(YELLOW_500, 0.35),
                                    YELLOW_400,
                                )),
                        )
                    } else {
                        space().width(0).into()
                    },
                    space().width(Length::Fill),
                    button(
                        row![
                            if copied {
                                icons::check(13.0, GREEN_400)
                            } else {
                                icons::copy(13.0, TEXT_LIGHT)
                            },
                            text(if copied {
                                "Copied PubKey"
                            } else {
                                "Copy Public Key"
                            })
                            .size(11)
                            .color(if copied {
                                GREEN_400
                            } else {
                                TEXT_LIGHT
                            }),
                        ]
                        .spacing(5)
                        .align_y(alignment::Vertical::Center),
                    )
                    .padding([5, 10])
                    .style(secondary_button)
                    .on_press(ModalMsg::SshKeyCopyPublic(kid_copy)),
                    button(
                        row![
                            icons::server(13.0, BRAND_300),
                            text("Deploy to Server").size(11).color(BRAND_300),
                        ]
                        .spacing(5)
                        .align_y(alignment::Vertical::Center),
                    )
                    .padding([5, 10])
                    .style(secondary_button)
                    .on_press(ModalMsg::SshKeyToggleDeploy(kid_deploy)),
                    crate::ui::hint::tip(
                        button(icons::trash(14.0, RED_400))
                            .padding(6)
                            .style(danger_ghost_button)
                            .on_press(ModalMsg::SshKeyAskDelete(kid_del)),
                        "Delete this key from the vault",
                    ),
                ]
                .spacing(8)
                .align_y(alignment::Vertical::Center),
                text(&k.fingerprint_sha256)
                    .size(11)
                    .font(FONT_MONO)
                    .color(TEXT_MUTED),
            ]
            .spacing(6);

            if let Some((_, question)) = st.confirm_delete.as_ref().filter(|(id, _)| id == &k.id) {
                card_col = card_col.push(crate::ui::confirm::confirm_row(
                    question.as_str(),
                    "Delete key",
                    ModalMsg::SshKeyDelete(k.id.clone()),
                    ModalMsg::CancelConfirm,
                ));
            }

            if deploying_this {
                let selected_srv = st
                    .deploy_server_id
                    .as_deref()
                    .and_then(|sid| server_options.iter().find(|o| o.id == sid))
                    .cloned();
                let deploy_btn = button(
                    text(if st.busy {
                        "Deploying..."
                    } else {
                        "Install Public Key"
                    })
                    .size(12)
                    .font(FONT_MONO_BOLD)
                    .color(Color::WHITE),
                )
                .padding([7, 12])
                .style(brand_button);
                let deploy_btn = if !st.busy && selected_srv.is_some() {
                    deploy_btn.on_press(ModalMsg::SshKeyDeploySubmit)
                } else {
                    deploy_btn
                };

                card_col = card_col.push(
                    container(
                        row![
                            pick_list(
                                server_options.clone(),
                                selected_srv,
                                ModalMsg::SshKeySelectDeployServer
                            )
                            .placeholder("Choose saved server to authorize...")
                            .width(Length::Fill)
                            .padding([6, 10])
                            .text_size(12)
                            .style(dark_pick_list),
                            deploy_btn,
                        ]
                        .spacing(8)
                        .align_y(alignment::Vertical::Center),
                    )
                    .padding(10)
                    .style(|_| container::Style {
                        background: Some(Background::Color(DARK_800)),
                        border: Border {
                            color: rgba(BRAND_500, 0.3),
                            width: 1.0,
                            radius: 8.0.into(),
                        },
                        snap: true,
                        ..Default::default()
                    }),
                );
            }

            keys_col = keys_col.push(
                container(card_col)
                    .width(Length::Fill)
                    .padding(14)
                    .style(dark_card),
            );
        }
    }

    content = content.push(
        scrollable(keys_col)
            .height(Length::Fixed(310.0))
            .style(dark_scrollable),
    );

    container(content)
        .width(Length::Fixed(720.0))
        .padding(24)
        .style(modal_card)
        .into()
}

fn view_connecting<'a>(st: &'a ConnectingModalState) -> Element<'a, ModalMsg> {
    let badge = if st.error.is_some() {
        container(text("FAILED").size(11).font(FONT_MONO_BOLD).color(RED_400))
            .padding([3, 10])
            .style(pill_badge(
                rgba(RED_500, 0.16),
                rgba(RED_500, 0.35),
                RED_400,
            ))
    } else if st.auth_prompt.is_some() {
        container(
            text("VERIFICATION")
                .size(11)
                .font(FONT_MONO_BOLD)
                .color(YELLOW_400),
        )
        .padding([3, 10])
        .style(pill_badge(
            rgba(YELLOW_500, 0.16),
            rgba(YELLOW_500, 0.35),
            YELLOW_400,
        ))
    } else if st.host_key_prompt.is_some() {
        container(
            text("VERIFY HOST")
                .size(11)
                .font(FONT_MONO_BOLD)
                .color(YELLOW_400),
        )
        .padding([3, 10])
        .style(pill_badge(
            rgba(YELLOW_500, 0.16),
            rgba(YELLOW_500, 0.35),
            YELLOW_400,
        ))
    } else {
        container(
            text(format!("{} ms", st.elapsed_ms))
                .size(11)
                .font(FONT_MONO_BOLD)
                .color(BRAND_300),
        )
        .padding([3, 10])
        .style(pill_badge(
            rgba(BRAND_500, 0.16),
            rgba(BRAND_500, 0.35),
            BRAND_300,
        ))
    };

    let header = row![
        os_logo(st.os.as_deref(), &st.server_name, 42.0),
        column![
            row![
                text(if st.server_name.is_empty() {
                    &st.host
                } else {
                    &st.server_name
                })
                .size(17)
                .font(FONT_UI_BOLD)
                .color(TEXT_PRIMARY),
                badge,
            ]
            .spacing(10)
            .align_y(alignment::Vertical::Center),
            text(format!("{}@{}:{}", st.username, st.host, st.port))
                .size(12)
                .font(FONT_MONO_MEDIUM)
                .color(TEXT_SECONDARY),
        ]
        .spacing(4),
        space().width(Length::Fill),
        button(icons::x_close(16.0, TEXT_SECONDARY))
            .padding(6)
            .style(ghost_icon_button)
            .on_press(ModalMsg::Close),
    ]
    .spacing(14)
    .align_y(alignment::Vertical::Center);

    let mut log_col = column![].spacing(4);
    for (idx, line) in st.logs.iter().enumerate() {
        let is_last = idx + 1 == st.logs.len();
        let waiting_for_user = st.host_key_prompt.is_some() || st.auth_prompt.is_some();
        let line_txt = if is_last && st.error.is_none() && !waiting_for_user && st.blink_on {
            format!("❯ {line} █")
        } else {
            format!("❯ {line}")
        };
        log_col = log_col.push(text(line_txt).size(12).font(FONT_MONO).color(
            if is_last && st.error.is_some() {
                RED_400
            } else if is_last {
                TEXT_PRIMARY
            } else {
                TEXT_SECONDARY
            },
        ));
    }

    let log_box = container(
        scrollable(log_col)
            .height(Length::Fixed(160.0))
            .style(dark_scrollable),
    )
    .width(Length::Fill)
    .padding(14)
    .style(|_| container::Style {
        background: Some(Background::Color(DARK_900)),
        border: Border {
            color: DARK_700,
            width: 1.0,
            radius: 10.0.into(),
        },
        snap: true,
        ..Default::default()
    });

    let mut content = column![header, log_box].spacing(16);

    if let Some(prompt) = &st.host_key_prompt {
        let is_mismatch = prompt.mismatch_expected.is_some();
        let accent = if is_mismatch { RED_400 } else { ORANGE_400 };
        let pid = prompt.prompt_id;

        let mut prompt_col = column![
            row![
                if is_mismatch {
                    icons::alert_triangle(18.0, RED_400)
                } else {
                    icons::shield_check(18.0, ORANGE_400)
                },
                text(if is_mismatch {
                    "WARNING: Remote Host Key Changed! (Possible MITM)"
                } else {
                    "Trust New SSH Host Key (TOFU Verification)"
                })
                .size(13)
                .font(FONT_MONO_BOLD)
                .color(accent),
            ]
            .spacing(8)
            .align_y(alignment::Vertical::Center),
            text(format!(
                "Host: {}:{}   ·   Algorithm: {}",
                prompt.host, prompt.port, prompt.algorithm
            ))
            .size(12)
            .color(TEXT_LIGHT),
            text(format!("Fingerprint: {}", prompt.fingerprint_sha256))
                .size(11)
                .font(FONT_MONO)
                .color(TEXT_PRIMARY),
        ]
        .spacing(6);

        if let Some(expected) = &prompt.mismatch_expected {
            prompt_col = prompt_col.push(
                text(format!("Previously trusted: {expected}"))
                    .size(11)
                    .font(FONT_MONO)
                    .color(RED_400),
            );
        }

        let trust_btn = button(
            text(if is_mismatch {
                "Override & Trust New Key"
            } else {
                "Trust & Connect"
            })
            .size(12)
            .font(FONT_MONO_BOLD)
            .color(Color::WHITE),
        )
        .padding([8, 14])
        .on_press(ModalMsg::RespondHostKey(pid, true));
        let trust_btn = if is_mismatch {
            trust_btn.style(danger_button)
        } else {
            trust_btn.style(brand_button)
        };

        prompt_col = prompt_col.push(
            row![
                space().width(Length::Fill),
                button(text("Reject").size(12).color(TEXT_LIGHT))
                    .padding([8, 14])
                    .style(secondary_button)
                    .on_press(ModalMsg::RespondHostKey(pid, false)),
                trust_btn,
            ]
            .spacing(8),
        );

        let prompt_box = container(prompt_col)
            .width(Length::Fill)
            .padding(14)
            .style(move |_| container::Style {
                background: Some(Background::Color(rgba(accent, 0.08))),
                border: Border {
                    color: rgba(accent, 0.4),
                    width: 1.0,
                    radius: 10.0.into(),
                },
                snap: true,
                ..Default::default()
            });
        content = content.push(prompt_box);
    }

    if let Some(prompt) = &st.auth_prompt {
        let pid = prompt.prompt_id;
        let title = if prompt.name.trim().is_empty() {
            "The server asks for additional verification"
        } else {
            prompt.name.trim()
        };
        let mut prompt_col = column![row![
            icons::shield_check(18.0, ORANGE_400),
            text(title).size(13).font(FONT_MONO_BOLD).color(ORANGE_400),
        ]
        .spacing(8)
        .align_y(alignment::Vertical::Center),]
        .spacing(6);
        if !prompt.instructions.trim().is_empty() {
            prompt_col =
                prompt_col.push(text(prompt.instructions.trim()).size(12).color(TEXT_LIGHT));
        }
        for (idx, (label, echo)) in prompt.prompts.iter().enumerate() {
            let value = prompt.answers.get(idx).map(String::as_str).unwrap_or("");
            prompt_col = prompt_col
                .push(text(label.trim()).size(12).color(TEXT_LIGHT))
                .push(
                    text_input("", value)
                        .secure(!*echo)
                        .on_input(move |v| ModalMsg::AuthPromptInput(idx, v))
                        .on_submit(ModalMsg::RespondAuthPrompt(pid, true))
                        .padding([8, 10])
                        .size(13)
                        .style(dark_input),
                );
        }
        prompt_col = prompt_col.push(
            row![
                space().width(Length::Fill),
                button(text("Cancel login").size(12).color(TEXT_LIGHT))
                    .padding([8, 14])
                    .style(secondary_button)
                    .on_press(ModalMsg::RespondAuthPrompt(pid, false)),
                button(
                    text("Continue")
                        .size(12)
                        .font(FONT_MONO_BOLD)
                        .color(Color::WHITE),
                )
                .padding([8, 14])
                .style(brand_button)
                .on_press(ModalMsg::RespondAuthPrompt(pid, true)),
            ]
            .spacing(8),
        );
        content = content.push(
            container(prompt_col)
                .width(Length::Fill)
                .padding(14)
                .style(|_| container::Style {
                    background: Some(Background::Color(rgba(ORANGE_400, 0.08))),
                    border: Border {
                        color: rgba(ORANGE_400, 0.4),
                        width: 1.0,
                        radius: 10.0.into(),
                    },
                    snap: true,
                    ..Default::default()
                }),
        );
    }

    if let Some(err) = &st.error {
        content = content.push(error_banner(err)).push(
            row![
                space().width(Length::Fill),
                button(text("Close").size(13).color(TEXT_LIGHT))
                    .padding([8, 16])
                    .style(secondary_button)
                    .on_press(ModalMsg::Close),
                button(
                    text("Retry Connection")
                        .size(13)
                        .font(FONT_MONO_BOLD)
                        .color(Color::WHITE)
                )
                .padding([8, 16])
                .style(brand_button)
                .on_press(ModalMsg::ConnectingRetry),
            ]
            .spacing(10),
        );
    }

    container(content)
        .width(Length::Fixed(560.0))
        .padding(24)
        .style(modal_card)
        .into()
}

fn view_settings<'a>(
    st: &'a SettingsModalState,
    known_hosts: &'a [KnownHostEntry],
    updater: &'a AppUpdateState,
) -> Element<'a, ModalMsg> {
    let header = row![
        container(icons::settings(18.0, BRAND_400))
            .padding(9)
            .style(|_| container::Style {
                background: Some(Background::Color(rgba(BRAND_500, 0.14))),
                border: Border {
                    color: rgba(BRAND_500, 0.3),
                    width: 1.0,
                    radius: 10.0.into(),
                },
                snap: true,
                ..Default::default()
            }),
        column![
            text("Settings")
                .size(18)
                .font(FONT_UI_BOLD)
                .color(TEXT_PRIMARY),
            text(format!("Glyph v{APP_VERSION}"))
                .size(11)
                .color(TEXT_SECONDARY),
        ]
        .spacing(2),
        space().width(Length::Fill),
        button(icons::x_close(16.0, TEXT_SECONDARY))
            .padding(6)
            .style(ghost_icon_button)
            .on_press(ModalMsg::Close),
    ]
    .spacing(12)
    .align_y(alignment::Vertical::Center);

    let nav_btn = |tab: SettingsTab, label: &'static str, icon_el: Element<'a, ModalMsg>| {
        let active = st.active_tab == tab;
        button(
            row![
                icon_el,
                text(label)
                    .size(12)
                    .font(if active { FONT_UI_SEMIBOLD } else { FONT_UI })
                    .color(if active { BRAND_300 } else { TEXT_LIGHT }),
            ]
            .spacing(10)
            .align_y(alignment::Vertical::Center),
        )
        .width(Length::Fill)
        .padding([10, 12])
        .style(move |_, status| {
            let bg = if active {
                rgba(BRAND_500, 0.16)
            } else if matches!(status, button::Status::Hovered) {
                DARK_700
            } else {
                Color::TRANSPARENT
            };
            button::Style {
                background: Some(Background::Color(bg)),
                border: Border {
                    color: if active {
                        rgba(BRAND_500, 0.4)
                    } else {
                        Color::TRANSPARENT
                    },
                    width: if active { 1.0 } else { 0.0 },
                    radius: 8.0.into(),
                },
                snap: true,
                ..Default::default()
            }
        })
        .on_press(ModalMsg::SelectSettingsTab(tab))
    };

    let sidebar = container(
        column![
            nav_btn(
                SettingsTab::Interface,
                "Interface & Mode",
                icons::monitor(15.0, BRAND_400).into(),
            ),
            nav_btn(
                SettingsTab::AiAgents,
                "AI Agents (MCP)",
                icons::sparkles(15.0, BRAND_400).into(),
            ),
            nav_btn(
                SettingsTab::Security,
                "Security & Hosts",
                icons::shield_check(15.0, GREEN_400).into(),
            ),
            nav_btn(
                SettingsTab::Sync,
                "E2EE Vault Sync",
                icons::cloud_download(15.0, BRAND_400).into(),
            ),
            nav_btn(
                SettingsTab::Mobile,
                "Glyph Mobile",
                icons::smartphone(15.0, PURPLE_400).into(),
            ),
            nav_btn(
                SettingsTab::Updates,
                "Updates",
                icons::refresh_cw(15.0, ORANGE_400).into(),
            ),
        ]
        .spacing(6),
    )
    .width(Length::Fixed(185.0))
    .height(Length::Fill)
    .padding(12)
    .style(|_| container::Style {
        background: Some(Background::Color(DARK_800)),
        border: Border {
            color: DARK_700,
            width: 1.0,
            radius: 12.0.into(),
        },
        snap: true,
        ..Default::default()
    });

    let right_pane: Element<'a, ModalMsg> = match st.active_tab {
        SettingsTab::Interface => view_settings_interface(st),
        SettingsTab::AiAgents => view_settings_mcp(st),
        SettingsTab::Security => view_settings_security(st, known_hosts),
        SettingsTab::Sync => view_settings_sync(st),
        SettingsTab::Mobile => view_settings_mobile(),
        SettingsTab::Updates => view_settings_updates(updater),
    };

    let split = row![
        sidebar,
        container(
            scrollable(right_pane)
                .height(Length::Fill)
                .style(dark_scrollable)
        )
        .width(Length::Fill)
        .height(Length::Fill)
        .padding([0, 4]),
    ]
    .spacing(16)
    .height(Length::Fixed(470.0));

    let content = column![
        header,
        split,
        row![
            space().width(Length::Fill),
            button(
                text("Done")
                    .size(13)
                    .font(FONT_UI_SEMIBOLD)
                    .color(Color::WHITE)
            )
            .padding([8, 20])
            .style(brand_button)
            .on_press(ModalMsg::Close),
        ],
    ]
    .spacing(14);

    container(content)
        .width(Length::Fixed(780.0))
        .padding(24)
        .style(modal_card)
        .into()
}

fn view_settings_interface<'a>(st: &'a SettingsModalState) -> Element<'a, ModalMsg> {
    let mode_card =
        |mode: UiLaunchMode, title: &'static str, desc: &'static str| -> Element<'a, ModalMsg> {
            let selected = st.ui_launch_mode == mode;
            let badge_txt = if selected { "Active Default" } else { "Select" };
            let badge_col = if selected { GREEN_400 } else { TEXT_LIGHT };
            let badge_bg = if selected {
                rgba(GREEN_500, 0.16)
            } else {
                rgba(DARK_600, 0.45)
            };

            button(
                column![
                    row![
                        if mode == UiLaunchMode::DesktopGui {
                            icons::monitor(16.0, BRAND_400)
                        } else {
                            icons::terminal(16.0, BRAND_400)
                        },
                        text(title).size(14).font(FONT_UI_BOLD).color(TEXT_PRIMARY),
                        space().width(Length::Fill),
                        container(
                            text(badge_txt)
                                .size(10)
                                .font(FONT_MONO_BOLD)
                                .color(badge_col),
                        )
                        .padding([3, 8])
                        .style(pill_badge(
                            badge_bg,
                            rgba(badge_col, 0.35),
                            badge_col
                        )),
                    ]
                    .spacing(8)
                    .align_y(alignment::Vertical::Center),
                    text(desc).size(11).color(TEXT_SECONDARY),
                ]
                .spacing(6),
            )
            .width(Length::Fill)
            .padding(14)
            .style(move |_, status| {
                let hovered = matches!(status, button::Status::Hovered);
                button::Style {
                    background: Some(Background::Color(if selected {
                        rgba(BRAND_500, 0.12)
                    } else if hovered {
                        DARK_700
                    } else {
                        DARK_800
                    })),
                    border: Border {
                        color: if selected {
                            BRAND_400
                        } else if hovered {
                            DARK_600
                        } else {
                            DARK_700
                        },
                        width: if selected { 1.5 } else { 1.0 },
                        radius: 10.0.into(),
                    },
                    snap: true,
                    ..Default::default()
                }
            })
            .on_press(ModalMsg::SetUiLaunchMode(mode))
            .into()
        };

    let cli_info = st
        .cli_bin_path
        .as_deref()
        .map(|p| format!("CLI / TUI Binary: {p}"))
        .unwrap_or_else(|| {
            "CLI / TUI Binary: glyph-cli (not detected next to Desktop binary)".to_string()
        });

    let mut col = column![
        column![
            text("Interface & Default Launch Mode")
                .size(15)
                .font(FONT_UI_BOLD)
                .color(TEXT_PRIMARY),
            text("Choose how Glyph opens by default, or use both side-by-side anytime.")
                .size(11)
                .color(TEXT_SECONDARY),
        ]
        .spacing(3),
        mode_card(
            UiLaunchMode::DesktopGui,
            "Desktop GUI (Recommended Default)",
            "Full graphical workspace with server cards, multi-tab GPU terminal, dual-pane SFTP, VNC-over-SSH, tunnels, and live telemetry charts."
        ),
        mode_card(
            UiLaunchMode::TerminalTui,
            "Terminal TUI (glyph-cli)",
            "Fast, keyboard-driven terminal interface for SSH shells, live telemetry gauges, and Docker containers. Press 'g' inside the TUI anytime to open the Desktop GUI."
        ),
        container(
            column![
                row![
                    column![
                        text("Open Terminal UI Right Now")
                            .size(13)
                            .font(FONT_UI_BOLD)
                            .color(TEXT_PRIMARY),
                        text("Launch an interactive Terminal TUI window without changing your default Desktop GUI mode.")
                            .size(11)
                            .color(TEXT_SECONDARY),
                    ]
                    .spacing(2)
                    .width(Length::Fill),
                    button(
                        row![
                            icons::terminal(14.0, Color::WHITE),
                            text("Launch Terminal TUI")
                                .size(12)
                                .font(FONT_UI_SEMIBOLD)
                                .color(Color::WHITE),
                        ]
                        .spacing(7)
                        .align_y(alignment::Vertical::Center),
                    )
                    .padding([8, 14])
                    .style(brand_button)
                    .on_press(ModalMsg::LaunchTerminalTuiNow),
                ]
                .spacing(12)
                .align_y(alignment::Vertical::Center),
                text(cli_info).size(10).font(FONT_MONO).color(TEXT_MUTED),
            ]
            .spacing(8),
        )
        .width(Length::Fill)
        .padding(14)
        .style(dark_card),
        container(
            column![
                text("Network requests Glyph makes by itself")
                    .size(13)
                    .font(FONT_UI_BOLD)
                    .color(TEXT_PRIMARY),
                row![
                    checkbox(st.check_updates_on_startup)
                        .on_toggle(ModalMsg::CheckUpdatesOnStartupToggled),
                    text("Check GitHub for a new Glyph version when the app starts (api.github.com)")
                        .size(11)
                        .color(TEXT_LIGHT),
                ]
                .spacing(8)
                .align_y(alignment::Vertical::Center),
                row![
                    checkbox(st.fetch_os_icons).on_toggle(ModalMsg::FetchOsIconsToggled),
                    text("Download operating system icons for server cards (cdn.jsdelivr.net sees which systems your servers run)")
                        .size(11)
                        .color(TEXT_LIGHT),
                ]
                .spacing(8)
                .align_y(alignment::Vertical::Center),
                text("Checking for updates by hand in Settings > Updates still works when the first box is off.")
                    .size(10)
                    .color(TEXT_MUTED),
            ]
            .spacing(8),
        )
        .width(Length::Fill)
        .padding(14)
        .style(dark_card),
    ]
    .spacing(10);

    if let Some(err) = &st.network_prefs_error {
        col = col.push(error_banner(err));
    }
    if let Some(msg) = &st.ui_mode_status {
        col = col.push(success_banner(msg));
    }
    if let Some(err) = &st.ui_mode_error {
        col = col.push(error_banner(err));
    }

    col.into()
}

fn view_settings_mcp<'a>(st: &'a SettingsModalState) -> Element<'a, ModalMsg> {
    // A listener that failed to start outranks the access mode: nothing can
    // reach the API then, whatever the mode says.
    let (api_badge_lbl, api_badge_col) = match (&st.api_state, st.agent_access.mode) {
        (Err(_), _) => ("Local API not running", RED_400),
        (Ok(()), AgentAccessMode::Off) => ("Agent access off", RED_400),
        (Ok(()), AgentAccessMode::ReadOnly) => ("Agent access: read-only", GREEN_400),
        (Ok(()), AgentAccessMode::Full) => ("Agent access: full", ORANGE_400),
    };
    let mut col = column![
        row![
            column![
                text("Model Context Protocol (MCP)")
                    .size(15)
                    .font(FONT_UI_BOLD)
                    .color(TEXT_PRIMARY),
                text("Let an AI agent in Antigravity, Claude, Cursor, or VS Code work on your saved servers.")
                    .size(11)
                    .color(TEXT_SECONDARY),
            ]
            .spacing(3),
            space().width(Length::Fill),
            button(
                row![
                    icons::refresh_cw(13.0, TEXT_LIGHT),
                    text("Rescan").size(11).color(TEXT_LIGHT),
                ]
                .spacing(5)
                .align_y(alignment::Vertical::Center),
            )
            .padding([6, 10])
            .style(secondary_button)
            .on_press(ModalMsg::RefreshMcpClients),
        ]
        .align_y(alignment::Vertical::Center),
        container(
            column![
                row![
                    container(text(api_badge_lbl).size(10).font(FONT_UI_BOLD).color(api_badge_col))
                        .padding([2, 8])
                        .style(pill_badge(rgba(api_badge_col, 0.14), rgba(api_badge_col, 0.35), api_badge_col)),
                    text(match &st.api_state {
                        Ok(()) => format!("127.0.0.1:{}", st.api_port),
                        Err(e) => format!("127.0.0.1:{} did not start: {e}", st.api_port),
                    })
                        .size(12)
                        .font(FONT_MONO_MEDIUM)
                        .color(TEXT_LIGHT),
                ]
                .spacing(8)
                .align_y(alignment::Vertical::Center),
                text(format!("MCP Binary: {}", st.mcp_bin_path))
                    .size(10)
                    .font(FONT_MONO)
                    .color(TEXT_MUTED),
                text(format!("Bearer Token: {}", st.mcp_token_path))
                    .size(10)
                    .font(FONT_MONO)
                    .color(TEXT_MUTED),
            ]
            .spacing(4),
        )
        .width(Length::Fill)
        .padding(12)
        .style(dark_card),
    ]
    .spacing(10);

    let access_note = match st.agent_access.mode {
        AgentAccessMode::Off => "Every agent request is refused.",
        AgentAccessMode::ReadOnly => {
            "Agents can list servers, read files and logs, and fetch statistics. They cannot run commands or change anything."
        }
        AgentAccessMode::Full => {
            "Agents can run any shell command on every saved server with its saved login, and write or delete files. Text an agent reads on a server can steer what it does next."
        }
    };
    let mut access_col = column![
        row![
            text("Agent access")
                .size(12)
                .font(FONT_UI_BOLD)
                .color(TEXT_PRIMARY),
            space().width(Length::Fill),
            pick_list(
                AgentAccessMode::ALL,
                Some(st.agent_access.mode),
                ModalMsg::AgentAccessModeChanged,
            )
            .padding([6, 10])
            .text_size(12)
            .style(dark_pick_list),
        ]
        .spacing(8)
        .align_y(alignment::Vertical::Center),
        text(access_note).size(11).color(TEXT_SECONDARY),
    ]
    .spacing(8);
    if st.agent_access.mode != AgentAccessMode::Off {
        access_col = access_col.push(
            row![
                checkbox(st.agent_access.auto_trust_new_host_keys)
                    .on_toggle(ModalMsg::AgentAutoTrustHostKeysToggled),
                text("Let agents accept the host key of a server Glyph has never connected to")
                    .size(11)
                    .color(TEXT_LIGHT),
            ]
            .spacing(8)
            .align_y(alignment::Vertical::Center),
        );
    }
    if st.agent_access.mode == AgentAccessMode::Full {
        access_col = access_col.push(
            row![
                checkbox(st.agent_access.allow_non_loopback_remote_tunnels)
                    .on_toggle(ModalMsg::AgentWideRemoteTunnelsToggled),
                text("Let agents start reverse tunnels beyond 127.0.0.1 (exposes this computer's network to the server)")
                    .size(11)
                    .color(TEXT_LIGHT),
            ]
            .spacing(8)
            .align_y(alignment::Vertical::Center),
        );
    }
    col = col.push(
        container(access_col)
            .width(Length::Fill)
            .padding(12)
            .style(dark_card),
    );
    if let Some(err) = &st.agent_access_error {
        col = col.push(error_banner(err));
    }

    if let Some(msg) = &st.mcp_status {
        col = col.push(success_banner(msg));
    }
    if let Some(err) = &st.mcp_error {
        col = col.push(error_banner(err));
    }

    for c in &st.clients {
        let (badge_lbl, badge_col, badge_bg) = match c.status {
            McpClientStatus::Configured => ("Configured", GREEN_400, rgba(GREEN_500, 0.14)),
            McpClientStatus::LegacyOutdated => ("Legacy v2", ORANGE_400, rgba(ORANGE_400, 0.14)),
            McpClientStatus::OldLocation => ("Old location", ORANGE_400, rgba(ORANGE_400, 0.14)),
            McpClientStatus::NotConfigured => ("Not set up", YELLOW_400, rgba(YELLOW_500, 0.14)),
            McpClientStatus::NotInstalled => ("Not installed", TEXT_MUTED, rgba(DARK_600, 0.35)),
        };

        let expanded = st.expanded_snippet == Some(c.id);
        let copied = st.copied_snippet == Some(c.id);
        let btn_lbl = match c.status {
            McpClientStatus::Configured => "Re-apply",
            McpClientStatus::LegacyOutdated => "Upgrade to v3",
            McpClientStatus::OldLocation => "Move",
            _ => "Auto-Install",
        };

        let mut card_col = column![
            row![
                container(
                    text(c.id.badge_tag())
                        .size(10)
                        .font(FONT_MONO_BOLD)
                        .color(BRAND_300),
                )
                .padding([4, 7])
                .style(|_| container::Style {
                    background: Some(Background::Color(rgba(BRAND_500, 0.16))),
                    border: Border {
                        color: rgba(BRAND_500, 0.3),
                        width: 1.0,
                        radius: 6.0.into(),
                    },
                    snap: true,
                    ..Default::default()
                }),
                text(c.name)
                    .size(13)
                    .font(FONT_MONO_BOLD)
                    .color(TEXT_PRIMARY)
                    .wrapping(text::Wrapping::None),
                space().width(Length::Fill),
                container(
                    text(badge_lbl)
                        .size(10)
                        .font(FONT_MONO_BOLD)
                        .color(badge_col)
                        .wrapping(text::Wrapping::None),
                )
                .padding([3, 8])
                .style(pill_badge(badge_bg, rgba(badge_col, 0.35), badge_col)),
                button(text("JSON").size(11).color(TEXT_LIGHT))
                    .padding([5, 9])
                    .style(secondary_button)
                    .on_press(ModalMsg::ToggleMcpSnippet(c.id)),
                button(
                    text(btn_lbl)
                        .size(11)
                        .font(FONT_MONO_BOLD)
                        .color(Color::WHITE),
                )
                .padding([5, 11])
                .style(brand_button)
                .on_press(ModalMsg::AutoInstallMcp(c.id)),
            ]
            .spacing(8)
            .align_y(alignment::Vertical::Center),
            container(
                text(c.config_path.display().to_string())
                    .size(10)
                    .font(FONT_MONO)
                    .color(TEXT_MUTED),
            )
            .width(Length::Fill)
            .clip(true),
        ]
        .spacing(6);

        if expanded {
            let snippet = build_config_snippet(c.format, None, Path::new(&st.mcp_bin_path));
            card_col = card_col.push(
                container(
                    column![
                        row![
                            text("Config Snippet").size(10).color(TEXT_MUTED),
                            space().width(Length::Fill),
                            button(
                                row![
                                    if copied {
                                        icons::check(11.0, GREEN_400)
                                    } else {
                                        icons::copy(11.0, TEXT_SECONDARY)
                                    },
                                    text(if copied { "Copied" } else { "Copy" })
                                        .size(10)
                                        .color(if copied { GREEN_400 } else { TEXT_LIGHT }),
                                ]
                                .spacing(4)
                                .align_y(alignment::Vertical::Center),
                            )
                            .padding([3, 8])
                            .style(secondary_button)
                            .on_press(ModalMsg::CopyMcpSnippet(c.id)),
                        ]
                        .align_y(alignment::Vertical::Center),
                        text(snippet).size(10).font(FONT_MONO).color(TEXT_LIGHT),
                    ]
                    .spacing(6),
                )
                .width(Length::Fill)
                .padding(10)
                .style(|_| container::Style {
                    background: Some(Background::Color(DARK_900)),
                    border: Border {
                        color: DARK_700,
                        width: 1.0,
                        radius: 8.0.into(),
                    },
                    snap: true,
                    ..Default::default()
                }),
            );
        }

        col = col.push(
            container(card_col)
                .width(Length::Fill)
                .padding(12)
                .style(|_| container::Style {
                    background: Some(Background::Color(DARK_800)),
                    border: Border {
                        color: DARK_700,
                        width: 1.0,
                        radius: 10.0.into(),
                    },
                    snap: true,
                    ..Default::default()
                }),
        );
    }

    // Collapsible Custom / Manual Setup
    let custom_toggle = button(
        row![
            icons::sliders(13.0, BRAND_300),
            text("Custom / Manual Config Writer")
                .size(12)
                .font(FONT_MONO_BOLD)
                .color(BRAND_300),
            space().width(Length::Fill),
            icons::chevron_down(14.0, TEXT_MUTED),
        ]
        .spacing(8)
        .align_y(alignment::Vertical::Center),
    )
    .width(Length::Fill)
    .padding([10, 12])
    .style(secondary_button)
    .on_press(ModalMsg::ToggleCustomMcp);

    col = col.push(custom_toggle);

    if st.show_custom {
        let formats = vec![
            McpConfigFormat::McpServers,
            McpConfigFormat::Copilot,
            McpConfigFormat::VsCode,
            McpConfigFormat::Custom,
        ];
        let preview = build_config_snippet(
            st.custom_format,
            Some(st.custom_key.as_str()),
            Path::new(&st.mcp_bin_path),
        );
        let mut custom_col = column![
            row![
                text_input("Path to the MCP config file (JSON)", &st.custom_path)
                    .on_input(ModalMsg::CustomMcpPathChanged)
                    .padding([8, 10])
                    .size(12)
                    .font(FONT_MONO)
                    .width(Length::Fill)
                    .style(dark_input),
                button(text("Browse").size(12).color(TEXT_LIGHT))
                    .padding([8, 12])
                    .style(secondary_button)
                    .on_press(ModalMsg::BrowseCustomMcpPath),
            ]
            .spacing(8),
            pick_list(
                formats,
                Some(st.custom_format),
                ModalMsg::CustomMcpFormatChanged
            )
            .padding([8, 12])
            .text_size(12)
            .width(Length::Fill)
            .style(dark_pick_list),
        ]
        .spacing(8);

        if st.custom_format == McpConfigFormat::Custom {
            custom_col = custom_col.push(
                text_input(
                    "Dot-separated key path (e.g. mcpServers or tools.mcp)",
                    &st.custom_key,
                )
                .on_input(ModalMsg::CustomMcpKeyChanged)
                .padding([8, 10])
                .size(12)
                .font(FONT_MONO)
                .width(Length::Fill)
                .style(dark_input),
            );
        }

        custom_col = custom_col
            .push(
                container(text(preview).size(10).font(FONT_MONO).color(TEXT_LIGHT))
                    .width(Length::Fill)
                    .padding(10)
                    .style(dark_card),
            )
            .push(row![
                space().width(Length::Fill),
                button(
                    text("Write to Config")
                        .size(12)
                        .font(FONT_MONO_BOLD)
                        .color(Color::WHITE),
                )
                .padding([8, 14])
                .style(brand_button)
                .on_press(ModalMsg::WriteCustomMcp),
            ]);

        col = col.push(
            container(custom_col)
                .width(Length::Fill)
                .padding(12)
                .style(dark_card),
        );
    }

    col.into()
}

fn view_settings_security<'a>(
    st: &'a SettingsModalState,
    known_hosts: &'a [KnownHostEntry],
) -> Element<'a, ModalMsg> {
    let vault_card = container(
        column![
            row![
                icons::shield_check(
                    16.0,
                    if st.encryption_available {
                        GREEN_400
                    } else {
                        YELLOW_400
                    }
                ),
                text("Encrypted Vault Status")
                    .size(13)
                    .font(FONT_MONO_BOLD)
                    .color(TEXT_PRIMARY),
                space().width(Length::Fill),
                text(if !st.key_storage_label.is_empty() {
                    st.key_storage_label.as_str()
                } else if st.encryption_available {
                    "OS Keyring Active"
                } else {
                    "Key file (protected by file permissions only)"
                })
                .size(11)
                .color(if st.encryption_available {
                    GREEN_400
                } else {
                    YELLOW_400
                }),
            ]
            .spacing(8)
            .align_y(alignment::Vertical::Center),
            text(format!("Vault location: {}", st.data_dir))
                .size(11)
                .font(FONT_MONO)
                .color(TEXT_MUTED),
        ]
        .spacing(6),
    )
    .width(Length::Fill)
    .padding(12)
    .style(dark_card);

    let mut kh_col = column![].spacing(6);
    if known_hosts.is_empty() {
        kh_col = kh_col.push(
            text("No SSH host keys trusted yet (TOFU populates on first connect).")
                .size(11)
                .color(TEXT_MUTED),
        );
    } else {
        for h in known_hosts {
            let hp = h.host_port.clone();
            let remove: Element<'a, ModalMsg> = if st.confirm_remove_host.is_asking(&h.host_port) {
                crate::ui::confirm::confirm_row(
                    "Stop trusting this key? The next connection asks again.",
                    "Remove",
                    ModalMsg::RemoveKnownHost(hp),
                    ModalMsg::CancelConfirm,
                )
            } else {
                crate::ui::hint::tip(
                    button(icons::trash(13.0, RED_400))
                        .padding(6)
                        .style(danger_ghost_button)
                        .on_press(ModalMsg::AskRemoveKnownHost(hp)),
                    "Remove this trusted host key",
                )
            };
            kh_col = kh_col.push(
                container(
                    row![
                        column![
                            text(format!("{}  ({})", h.host_port, h.algorithm))
                                .size(12)
                                .font(FONT_MONO_BOLD)
                                .color(TEXT_LIGHT),
                            text(&h.fingerprint_sha256)
                                .size(10)
                                .font(FONT_MONO)
                                .color(TEXT_MUTED),
                        ]
                        .spacing(2),
                        space().width(Length::Fill),
                        remove,
                    ]
                    .align_y(alignment::Vertical::Center),
                )
                .width(Length::Fill)
                .padding([8, 10])
                .style(dark_card),
            );
        }
    }
    if let Some(err) = &st.known_hosts_error {
        kh_col = kh_col.push(error_banner(err));
    }

    let mut lock_col = column![
        row![
            icons::lock_open(15.0, BRAND_400),
            text("App Lock Passcode & Idle Lock")
                .size(13)
                .font(FONT_MONO_BOLD)
                .color(TEXT_PRIMARY),
            space().width(Length::Fill),
            text(if st.lock_enabled { "Enabled" } else { "Disabled" })
                .size(11)
                .color(if st.lock_enabled { GREEN_400 } else { TEXT_MUTED }),
        ]
        .spacing(8)
        .align_y(alignment::Vertical::Center),
        text("The app lock hides Glyph's windows and pauses the tray and the agent API until the passcode is entered. It does not encrypt the vault: that is done with the key shown above.")
            .size(11)
            .color(TEXT_SECONDARY),
        row![
            text_input("New passcode (min 8 chars)", &st.lock_new_passcode)
                .secure(true)
                .on_input(ModalMsg::LockPasscodeInput)
                .padding([7, 10])
                .size(12)
                .style(dark_input),
            text_input("Confirm passcode", &st.lock_confirm_passcode)
                .secure(true)
                .on_input(ModalMsg::LockConfirmInput)
                .padding([7, 10])
                .size(12)
                .style(dark_input),
            text_input("Idle mins (0=off)", &st.lock_idle_mins)
                .on_input(ModalMsg::LockTimeoutInput)
                .padding([7, 10])
                .size(12)
                .width(Length::Fixed(110.0))
                .style(dark_input),
        ]
        .spacing(8),
    ]
    .spacing(8);

    let mut lock_btns = row![button(
        text(if st.lock_enabled {
            "Update Passcode"
        } else {
            "Enable Passcode"
        })
        .size(11)
        .color(Color::WHITE),
    )
    .padding([7, 12])
    .style(brand_button)
    .on_press(ModalMsg::SaveAppLock),]
    .spacing(8);
    if st.lock_enabled {
        lock_btns = lock_btns
            .push(
                button(text("Save Timeout").size(11).color(TEXT_LIGHT))
                    .padding([7, 10])
                    .style(secondary_button)
                    .on_press(ModalMsg::UpdateLockTimeout),
            )
            .push(
                button(text("Lock Now").size(11).color(BRAND_300))
                    .padding([7, 10])
                    .style(secondary_button)
                    .on_press(ModalMsg::LockNow),
            );
        if !st.confirm_disable_lock {
            lock_btns = lock_btns.push(
                button(text("Disable Lock").size(11))
                    .padding([7, 10])
                    .style(danger_ghost_button)
                    .on_press(ModalMsg::AskDisableAppLock),
            );
        }
    }
    lock_col = lock_col.push(lock_btns);
    if st.lock_enabled && st.confirm_disable_lock {
        lock_col = lock_col.push(crate::ui::confirm::confirm_row(
            "Turn the app lock off? Glyph will open without asking for the passcode.",
            "Disable lock",
            ModalMsg::DisableAppLock,
            ModalMsg::CancelConfirm,
        ));
    }
    if let Err(e) = parse_idle_minutes(&st.lock_idle_mins) {
        lock_col = lock_col.push(text(e).size(11).color(RED_400));
    }
    if let Some(msg) = &st.lock_status {
        lock_col = lock_col.push(success_banner(msg));
    }
    if let Some(err) = &st.lock_error {
        lock_col = lock_col.push(error_banner(err));
    }
    let lock_card = container(lock_col)
        .width(Length::Fill)
        .padding(12)
        .style(dark_card);

    let mut hl_col = column![row![
        icons::highlighter(15.0, BRAND_400),
        text("Terminal Highlight Rules (Regex)")
            .size(13)
            .font(FONT_MONO_BOLD)
            .color(TEXT_PRIMARY),
    ]
    .spacing(8)
    .align_y(alignment::Vertical::Center),]
    .spacing(8);

    for rule in &st.highlight_rules {
        let rid = rule.id.clone();
        hl_col = hl_col.push(
            row![
                checkbox(rule.enabled)
                    .on_toggle(move |_| ModalMsg::ToggleHighlightRule(rid.clone())),
                text(&rule.name)
                    .size(12)
                    .font(FONT_MONO_BOLD)
                    .color(TEXT_PRIMARY)
                    .width(Length::Fixed(110.0)),
                text(&rule.pattern)
                    .size(11)
                    .font(FONT_MONO)
                    .color(TEXT_SECONDARY)
                    .width(Length::Fill),
                text(&rule.color_hex)
                    .size(11)
                    .font(FONT_MONO)
                    .color(BRAND_300),
                button(icons::trash(12.0, RED_400))
                    .padding([4, 7])
                    .style(danger_ghost_button)
                    .on_press(ModalMsg::DeleteHighlightRule(rule.id.clone())),
            ]
            .spacing(8)
            .align_y(alignment::Vertical::Center),
        );
    }

    hl_col = hl_col.push(
        row![
            text_input("Name", &st.new_hl_name)
                .on_input(ModalMsg::NewHlName)
                .padding([6, 8])
                .size(12)
                .width(Length::FillPortion(2))
                .style(dark_input),
            text_input("Regex (e.g. (?i)error|panic)", &st.new_hl_pattern)
                .on_input(ModalMsg::NewHlPattern)
                .padding([6, 8])
                .size(12)
                .font(FONT_MONO)
                .width(Length::FillPortion(3))
                .style(dark_input),
            text_input("#f87171", &st.new_hl_color)
                .on_input(ModalMsg::NewHlColor)
                .padding([6, 8])
                .size(12)
                .font(FONT_MONO)
                .width(Length::Fixed(86.0))
                .style(dark_input),
            button(text("Add").size(11).color(Color::WHITE))
                .padding([6, 12])
                .style(brand_button)
                .on_press(ModalMsg::AddHighlightRule),
        ]
        .spacing(6)
        .align_y(alignment::Vertical::Center),
    );
    if let Some(err) = &st.hl_error {
        hl_col = hl_col.push(error_banner(err));
    }
    let hl_card = container(hl_col)
        .width(Length::Fill)
        .padding(12)
        .style(dark_card);

    column![
        vault_card,
        lock_card,
        hl_card,
        text("Trusted SSH Host Keys (TOFU Known Hosts)")
            .size(12)
            .font(FONT_MONO_BOLD)
            .color(TEXT_LIGHT),
        container(kh_col)
            .width(Length::Fill)
            .padding(10)
            .style(dark_card),
    ]
    .spacing(12)
    .into()
}

fn view_settings_sync<'a>(st: &'a SettingsModalState) -> Element<'a, ModalMsg> {
    let backend_btn = |label: &'static str, b: SyncBackend| {
        let active = st.sync_backend == b;
        button(
            text(label)
                .size(12)
                .color(if active { Color::WHITE } else { TEXT_LIGHT }),
        )
        .padding([7, 12])
        .style(if active {
            brand_button
        } else {
            secondary_button
        })
        .on_press(ModalMsg::SyncSelectBackend(b))
    };

    let mut col = column![
        text("End-to-End Encrypted Sync")
            .size(15)
            .font(FONT_MONO_BOLD)
            .color(TEXT_PRIMARY),
        text("Syncs servers, groups, identities, SSH keys, snippet packages, and highlight rules using AES-256-GCM. Only ciphertext leaves your device.")
            .size(11)
            .color(TEXT_SECONDARY),
        row![
            backend_btn("Disabled", SyncBackend::None),
            backend_btn("Local / Cloud Folder", SyncBackend::LocalFolder),
            backend_btn("WebDAV (Nextcloud / OwnCloud)", SyncBackend::WebDav),
        ]
        .spacing(8),
    ]
    .spacing(10);

    match st.sync_backend {
        SyncBackend::None => {
            col = col.push(
                container(
                    text("Choose a Local/Dropbox/OneDrive folder or WebDAV endpoint to enable encrypted multi-device sync.")
                        .size(12)
                        .color(TEXT_SECONDARY),
                )
                .width(Length::Fill)
                .padding(12)
                .style(dark_card),
            );
        }
        SyncBackend::LocalFolder => {
            col = col.push(
                container(
                    row![
                        text_input("Sync folder path...", &st.sync_folder_path)
                            .on_input(ModalMsg::SyncFolderInput)
                            .padding([8, 10])
                            .size(12)
                            .style(dark_input),
                        button(text("Browse...").size(12).color(TEXT_LIGHT))
                            .padding([8, 12])
                            .style(secondary_button)
                            .on_press(ModalMsg::SyncBrowseFolder),
                    ]
                    .spacing(8)
                    .align_y(alignment::Vertical::Center),
                )
                .width(Length::Fill)
                .padding(12)
                .style(dark_card),
            );
        }
        SyncBackend::WebDav => {
            col = col.push(
                container(
                    column![
                        text_input("WebDAV Base URL (e.g. https://cloud.example.com/remote.php/dav/files/user/Glyph)", &st.sync_webdav_url)
                            .on_input(ModalMsg::SyncWebdavUrl)
                            .padding([8, 10])
                            .size(12)
                            .style(dark_input),
                        row![
                            text_input("WebDAV Username", &st.sync_webdav_user)
                                .on_input(ModalMsg::SyncWebdavUser)
                                .padding([8, 10])
                                .size(12)
                                .style(dark_input),
                            text_input("WebDAV Password (blank keeps saved)", &st.sync_webdav_pass)
                                .secure(true)
                                .on_input(ModalMsg::SyncWebdavPass)
                                .padding([8, 10])
                                .size(12)
                                .style(dark_input),
                        ]
                        .spacing(8),
                        row![
                            checkbox(st.sync_allow_insecure_http)
                                .on_toggle(ModalMsg::SyncAllowInsecureHttpToggled),
                            text("Allow an http:// address (the WebDAV password is then sent unencrypted)")
                                .size(11)
                                .color(if st.sync_allow_insecure_http { YELLOW_400 } else { TEXT_LIGHT }),
                        ]
                        .spacing(8)
                        .align_y(alignment::Vertical::Center),
                    ]
                    .spacing(8),
                )
                .width(Length::Fill)
                .padding(12)
                .style(dark_card),
            );
        }
    }

    col = col.push(
        container(
            column![
                text("Sync Encryption Passphrase")
                    .size(12)
                    .font(FONT_MONO_BOLD)
                    .color(TEXT_LIGHT),
                text("At least 8 characters for a new sync location. Every device must use the same passphrase.")
                    .size(11)
                    .color(TEXT_SECONDARY),
                text_input("Required when running Sync Now (never written to disk)", &st.sync_passphrase)
                    .secure(true)
                    .on_input(ModalMsg::SyncPassphrase)
                    .padding([8, 10])
                    .size(12)
                    .style(dark_input),
                row![
                    button(text("Save Settings").size(12).color(TEXT_LIGHT))
                        .padding([8, 14])
                        .style(secondary_button)
                        .on_press(ModalMsg::SyncSaveConfig),
                    button(
                        text(if st.sync_busy { "Syncing..." } else { "Sync Now" })
                            .size(12)
                            .font(FONT_MONO_BOLD)
                            .color(Color::WHITE),
                    )
                    .padding([8, 16])
                    .style(brand_button)
                    .on_press_maybe((!st.sync_busy && st.sync_backend != SyncBackend::None).then_some(ModalMsg::SyncRunNow)),
                    space().width(Length::Fill),
                    text(
                        st.sync_last_at
                            .as_deref()
                            .map(|t| format!("Last sync: {t}"))
                            .unwrap_or_else(|| "Never synced".to_string())
                    )
                    .size(11)
                    .color(TEXT_MUTED),
                ]
                .spacing(10)
                .align_y(alignment::Vertical::Center),
            ]
            .spacing(8),
        )
        .width(Length::Fill)
        .padding(12)
        .style(dark_card),
    );

    if let Some(msg) = &st.sync_status {
        col = col.push(success_banner(msg));
    }
    if let Some(err) = &st.sync_error {
        col = col.push(error_banner(err));
    }

    col.into()
}

fn view_settings_mobile<'a>() -> Element<'a, ModalMsg> {
    container(
        column![
            icons::smartphone(38.0, BRAND_400),
            text("Glyph Mobile Companion (Android APK)")
                .size(16)
                .font(FONT_MONO_BOLD)
                .color(TEXT_PRIMARY),
            text("Carry your SSH servers, live 5-metric telemetry, PTY terminal, SFTP editor, and Docker manager on Android, which can import .glyph server exports.")
                .size(12)
                .color(TEXT_SECONDARY),
            button(
                row![
                    icons::qr_code(15.0, Color::WHITE),
                    text("Open Mobile QR & APK Downloader")
                        .size(12)
                        .font(FONT_MONO_BOLD)
                        .color(Color::WHITE),
                ]
                .spacing(8)
                .align_y(alignment::Vertical::Center),
            )
            .padding([10, 18])
            .style(brand_button)
            .on_press(ModalMsg::OpenMobileFromSettings),
        ]
        .spacing(12)
        .align_x(alignment::Horizontal::Center),
    )
    .width(Length::Fill)
    .padding(28)
    .align_x(alignment::Horizontal::Center)
    .style(dark_card)
    .into()
}

fn view_settings_updates<'a>(updater: &'a AppUpdateState) -> Element<'a, ModalMsg> {
    let busy = matches!(
        updater.stage,
        UpdateStage::Checking | UpdateStage::Downloading | UpdateStage::Installing
    );
    let check_btn = button(
        row![
            icons::refresh_cw(14.0, Color::WHITE),
            text(match updater.stage {
                UpdateStage::Checking => "Checking GitHub...",
                UpdateStage::Downloading => "Downloading...",
                UpdateStage::Installing => "Installing...",
                _ => "Check for Updates",
            })
            .size(12)
            .font(FONT_MONO_BOLD)
            .color(Color::WHITE),
        ]
        .spacing(8)
        .align_y(alignment::Vertical::Center),
    )
    .padding([9, 16])
    .style(brand_button);
    let check_btn = if busy {
        check_btn
    } else {
        check_btn.on_press(ModalMsg::CheckUpdates)
    };

    let mut col = column![container(
        row![
            column![
                text(format!("Glyph Desktop v{APP_VERSION}"))
                    .size(15)
                    .font(FONT_UI_BOLD)
                    .color(TEXT_PRIMARY),
                text("Made by TheLunatic1 (Salman Toha)")
                    .size(11)
                    .color(TEXT_SECONDARY),
            ]
            .spacing(3),
            space().width(Length::Fill),
            check_btn,
        ]
        .align_y(alignment::Vertical::Center),
    )
    .width(Length::Fill)
    .padding(16)
    .style(dark_card),]
    .spacing(12);

    if let Some(err) = &updater.error {
        col = col.push(error_banner(err));
    }

    if updater.stage == UpdateStage::Downloading {
        let pct = updater.progress.as_ref().map(|p| p.percent).unwrap_or(0);
        let spd = updater
            .progress
            .as_ref()
            .filter(|p| p.bytes_per_sec > 0.0)
            .map(|p| format!(" · {}", format_speed(p.bytes_per_sec)))
            .unwrap_or_default();
        col = col.push(
            container(
                row![
                    icons::download(15.0, BRAND_300),
                    text(format!("Downloading update... {pct}%{spd}"))
                        .size(12)
                        .font(FONT_MONO_BOLD)
                        .color(BRAND_300),
                    space().width(Length::Fill),
                    button(text("View Progress").size(11).color(Color::WHITE))
                        .padding([6, 12])
                        .style(brand_button)
                        .on_press(ModalMsg::OpenUpdateModal),
                ]
                .spacing(8)
                .align_y(alignment::Vertical::Center),
            )
            .width(Length::Fill)
            .padding(14)
            .style(dark_card),
        );
    }

    if updater.stage == UpdateStage::Downloaded {
        if let Some(dl) = &updater.downloaded {
            let install_label = if dl.install_kind == UpdateInstallKind::MacOsDmgOpen {
                "Open Disk Image"
            } else {
                "Restart & Install"
            };
            col = col.push(
                container(
                    row![
                        icons::check(15.0, GREEN_400),
                        text(format!("{} is ready ({})", dl.version, dl.asset_name))
                            .size(12)
                            .font(FONT_MONO_BOLD)
                            .color(GREEN_400),
                        space().width(Length::Fill),
                        button(text(install_label).size(11).color(Color::WHITE))
                            .padding([6, 12])
                            .style(brand_button)
                            .on_press(ModalMsg::InstallDownloadedUpdate),
                    ]
                    .spacing(8)
                    .align_y(alignment::Vertical::Center),
                )
                .width(Length::Fill)
                .padding(14)
                .style(dark_card),
            );
        }
    }

    if let Some(rel) = &updater.info {
        let newer = is_newer_version(APP_VERSION, &rel.version);
        let mut btn_row = row![].spacing(8).align_y(alignment::Vertical::Center);
        if newer
            && !matches!(
                updater.stage,
                UpdateStage::Downloading | UpdateStage::Downloaded
            )
        {
            btn_row = btn_row.push(
                button(
                    row![
                        icons::sparkles(12.0, Color::WHITE),
                        text("Release Notes").size(11).color(Color::WHITE),
                    ]
                    .spacing(5)
                    .align_y(alignment::Vertical::Center),
                )
                .padding([6, 10])
                .style(secondary_button)
                .on_press(ModalMsg::OpenUpdateModal),
            );
            if system_package_update_command().is_none()
                && select_desktop_update_asset(rel).is_some()
            {
                btn_row = btn_row.push(
                    button(
                        row![
                            icons::download(12.0, Color::WHITE),
                            text("Download & Install").size(11).color(Color::WHITE),
                        ]
                        .spacing(5)
                        .align_y(alignment::Vertical::Center),
                    )
                    .padding([6, 10])
                    .style(brand_button)
                    .on_press(ModalMsg::StartUpdateDownload),
                );
            }
        }
        btn_row = btn_row.push(
            button(
                row![
                    icons::external_link(12.0, TEXT_LIGHT),
                    text("Open Release").size(11).color(TEXT_LIGHT),
                ]
                .spacing(5)
                .align_y(alignment::Vertical::Center),
            )
            .padding([6, 10])
            .style(secondary_button)
            .on_press(ModalMsg::OpenUpdateReleaseUrl(rel.html_url.clone())),
        );

        let mut release_card = column![row![
            text(if newer {
                format!("New Release Available: {}", rel.tag_name)
            } else {
                format!("Up to date (Latest GitHub Release: {})", rel.tag_name)
            })
            .size(13)
            .font(FONT_MONO_BOLD)
            .color(if newer { BRAND_300 } else { GREEN_400 }),
            space().width(Length::Fill),
            btn_row,
        ]
        .align_y(alignment::Vertical::Center),]
        .spacing(6);

        if let Some(command) = system_package_update_command() {
            if newer {
                release_card = release_card.push(
                    text(format!("Update with: {command}"))
                        .size(11)
                        .font(FONT_MONO)
                        .color(TEXT_LIGHT),
                );
            }
        } else if let Some((asset, _)) = select_desktop_update_asset(rel) {
            let sz = if asset.size > 0 {
                format!(" ({})", format_bytes(asset.size))
            } else {
                String::new()
            };
            release_card = release_card.push(
                text(format!("Recommended package: {}{}", asset.name, sz))
                    .size(11)
                    .font(FONT_MONO)
                    .color(TEXT_MUTED),
            );
        } else if let Some(asset) = &rel.asset_name {
            release_card = release_card.push(
                text(format!("Recommended binary: {asset}"))
                    .size(11)
                    .font(FONT_MONO)
                    .color(TEXT_MUTED),
            );
        }

        col = col.push(
            container(release_card)
                .width(Length::Fill)
                .padding(14)
                .style(dark_card),
        );
    }

    col.into()
}

fn view_mobile<'a>(st: &'a MobileModalState) -> Element<'a, ModalMsg> {
    let ver_label = st.latest_version.clone().unwrap_or_else(|| {
        if st.loading {
            "Fetching...".into()
        } else {
            "Latest".into()
        }
    });

    let top_bar = container(space().width(Length::Fill).height(4.0))
        .width(Length::Fill)
        .style(|_| container::Style {
            background: Some(Background::Color(BRAND_500)),
            border: Border {
                radius: 4.0.into(),
                ..Default::default()
            },
            snap: true,
            ..Default::default()
        });

    let header = row![
        container(icons::smartphone(18.0, BRAND_400))
            .padding(9)
            .style(|_| container::Style {
                background: Some(Background::Color(rgba(BRAND_500, 0.14))),
                border: Border {
                    color: rgba(BRAND_500, 0.3),
                    width: 1.0,
                    radius: 10.0.into(),
                },
                snap: true,
                ..Default::default()
            }),
        column![
            row![
                text("Glyph Mobile")
                    .size(18)
                    .font(FONT_UI_BOLD)
                    .color(TEXT_PRIMARY),
                container(
                    text("Android APK")
                        .size(10)
                        .font(FONT_UI_BOLD)
                        .color(BRAND_300)
                )
                .padding([2, 8])
                .style(pill_badge(
                    rgba(BRAND_500, 0.14),
                    rgba(BRAND_500, 0.3),
                    BRAND_300
                )),
                container(
                    text(ver_label)
                        .size(10)
                        .font(FONT_MONO_MEDIUM)
                        .color(GREEN_400)
                )
                .padding([2, 8])
                .style(pill_badge(
                    rgba(GREEN_500, 0.14),
                    rgba(GREEN_500, 0.3),
                    GREEN_400
                )),
            ]
            .spacing(8)
            .align_y(alignment::Vertical::Center),
            text("Manage your infrastructure anywhere — TheLunatic1/glyph-app")
                .size(11)
                .color(TEXT_SECONDARY),
        ]
        .spacing(3),
        space().width(Length::Fill),
        button(icons::x_close(16.0, TEXT_SECONDARY))
            .padding(6)
            .style(ghost_icon_button)
            .on_press(ModalMsg::Close),
    ]
    .spacing(12)
    .align_y(alignment::Vertical::Center);

    let qr_card: Element<'a, ModalMsg> = if let Some(handle) = &st.qr_handle {
        container(
            image(handle.clone())
                .width(216)
                .height(216)
                .filter_method(image::FilterMethod::Nearest),
        )
        .padding(10)
        .style(|_| container::Style {
            background: Some(Background::Color(Color::WHITE)),
            border: Border {
                color: DARK_700,
                width: 1.0,
                radius: 12.0.into(),
            },
            snap: true,
            ..Default::default()
        })
        .into()
    } else {
        container(icons::qr_code(80.0, TEXT_MUTED))
            .width(Length::Fixed(236.0))
            .height(Length::Fixed(236.0))
            .center_x(Length::Fixed(236.0))
            .center_y(Length::Fixed(236.0))
            .style(dark_card)
            .into()
    };

    let is_apk = st.qr_mode == MobileQrMode::DirectApk;
    let mode_switch = row![
        button(
            text("Direct APK")
                .size(11)
                .font(FONT_MONO_BOLD)
                .color(if is_apk { Color::WHITE } else { TEXT_SECONDARY }),
        )
        .padding([6, 12])
        .style(move |_, _| {
            if is_apk {
                brand_button(&crate::theme::glyph_theme(), button::Status::Active)
            } else {
                secondary_button(&crate::theme::glyph_theme(), button::Status::Active)
            }
        })
        .on_press(ModalMsg::SelectMobileQrMode(MobileQrMode::DirectApk)),
        button(
            text("GitHub Page")
                .size(11)
                .font(FONT_MONO_BOLD)
                .color(if !is_apk {
                    Color::WHITE
                } else {
                    TEXT_SECONDARY
                }),
        )
        .padding([6, 12])
        .style(move |_, _| {
            if !is_apk {
                brand_button(&crate::theme::glyph_theme(), button::Status::Active)
            } else {
                secondary_button(&crate::theme::glyph_theme(), button::Status::Active)
            }
        })
        .on_press(ModalMsg::SelectMobileQrMode(MobileQrMode::GithubPage)),
    ]
    .spacing(8);

    let left_col = column![
        qr_card,
        mode_switch,
        text("Scan with Android camera to install")
            .size(11)
            .color(TEXT_MUTED),
    ]
    .spacing(10)
    .align_x(alignment::Horizontal::Center);

    let feat_box = |icon_el: Element<'a, ModalMsg>, title: &'static str, desc: &'static str| {
        container(
            column![
                row![
                    icon_el,
                    text(title)
                        .size(12)
                        .font(FONT_MONO_BOLD)
                        .color(TEXT_PRIMARY),
                ]
                .spacing(6)
                .align_y(alignment::Vertical::Center),
                text(desc).size(11).color(TEXT_SECONDARY),
            ]
            .spacing(4),
        )
        .width(Length::FillPortion(1))
        .padding(10)
        .style(dark_card)
    };

    let features = column![
        row![
            feat_box(
                icons::activity(14.0, GREEN_400).into(),
                "5-Metric Telemetry",
                "Live CPU, RAM, Disk, Network & GPU",
            ),
            feat_box(
                icons::terminal(14.0, BRAND_400).into(),
                "PTY Terminal",
                "Full color interactive mobile shell",
            ),
        ]
        .spacing(8),
        row![
            feat_box(
                icons::folder_open(14.0, ORANGE_400).into(),
                "SFTP & Editor",
                "Browse, upload & edit remote files",
            ),
            feat_box(
                icons::cube(14.0, PURPLE_400).into(),
                "Docker Manager",
                "Inspect, logs & restart containers",
            ),
        ]
        .spacing(8),
    ]
    .spacing(8);

    let sync_banner = container(
        row![
            icons::shield_check(16.0, BRAND_300),
            text("Move servers to Glyph Android: export a .glyph file here (server entries only; no SSH keys, identities or secrets) and import it in the app.")
                .size(11)
                .color(TEXT_LIGHT),
        ]
        .spacing(8)
        .align_y(alignment::Vertical::Center),
    )
    .width(Length::Fill)
    .padding(10)
    .style(|_| container::Style {
        background: Some(Background::Color(rgba(BRAND_500, 0.1))),
        border: Border {
            color: rgba(BRAND_500, 0.3),
            width: 1.0,
            radius: 10.0.into(),
        },
        snap: true,
        ..Default::default()
    });

    let right_col = column![
        features,
        sync_banner,
        row![
            button(
                row![
                    if st.copied {
                        icons::check(13.0, GREEN_400)
                    } else {
                        icons::copy(13.0, TEXT_LIGHT)
                    },
                    text(if st.copied { "Copied URL" } else { "Copy URL" })
                        .size(12)
                        .color(if st.copied { GREEN_400 } else { TEXT_LIGHT }),
                ]
                .spacing(6)
                .align_y(alignment::Vertical::Center),
            )
            .padding([9, 14])
            .style(secondary_button)
            .on_press(ModalMsg::CopyMobileUrl),
            button(
                row![
                    icons::download(13.0, Color::WHITE),
                    text(if st.direct_apk_url.is_some() && is_apk {
                        "Download APK"
                    } else {
                        "Open Release Page"
                    })
                    .size(12)
                    .font(FONT_MONO_BOLD)
                    .color(Color::WHITE),
                ]
                .spacing(6)
                .align_y(alignment::Vertical::Center),
            )
            .padding([9, 16])
            .style(brand_button)
            .on_press(ModalMsg::OpenMobileUrl),
        ]
        .spacing(8),
    ]
    .spacing(12)
    .width(Length::Fill);

    let mut content = column![
        top_bar,
        header,
        row![left_col, right_col]
            .spacing(20)
            .align_y(alignment::Vertical::Top),
    ]
    .spacing(14);

    if let Some(err) = &st.error {
        content = content.push(error_banner(err));
    }

    container(content)
        .width(Length::Fixed(720.0))
        .padding(24)
        .style(modal_card)
        .into()
}

/// A yellow box that scrolls once its content is taller than `max_height`.
fn notes_box<'a, M: 'a>(content: Element<'a, M>, max_height: f32) -> Element<'a, M> {
    container(scrollable(content).style(dark_scrollable))
        .max_height(max_height)
        .width(Length::Fill)
        .padding([9, 12])
        .style(pill_badge(
            rgba(YELLOW_500, 0.1),
            rgba(YELLOW_500, 0.35),
            YELLOW_400,
        ))
        .into()
}

fn error_banner<'a, M: 'a>(msg: &'a str) -> Element<'a, M> {
    container(
        row![
            icons::alert_triangle(15.0, RED_400),
            text(msg).size(12).color(RED_400),
        ]
        .spacing(8)
        .align_y(alignment::Vertical::Center),
    )
    .width(Length::Fill)
    .padding([9, 12])
    .style(|_| container::Style {
        background: Some(Background::Color(rgba(RED_500, 0.14))),
        border: Border {
            color: rgba(RED_500, 0.35),
            width: 1.0,
            radius: 8.0.into(),
        },
        snap: true,
        ..Default::default()
    })
    .into()
}

fn success_banner<'a, M: 'a>(msg: &'a str) -> Element<'a, M> {
    container(
        row![
            icons::check(15.0, GREEN_400),
            text(msg).size(12).color(GREEN_400),
        ]
        .spacing(8)
        .align_y(alignment::Vertical::Center),
    )
    .width(Length::Fill)
    .padding([9, 12])
    .style(|_| container::Style {
        background: Some(Background::Color(rgba(GREEN_500, 0.14))),
        border: Border {
            color: rgba(GREEN_500, 0.35),
            width: 1.0,
            radius: 8.0.into(),
        },
        snap: true,
        ..Default::default()
    })
    .into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn export_needs_a_password() {
        // Typed once, as in 3.0.3.
        assert!(export_password_error("").is_some());
        assert_eq!(export_password_error("hunter22"), None);
    }

    #[test]
    fn idle_minutes_are_validated_not_defaulted() {
        assert_eq!(parse_idle_minutes(" 15 "), Ok(15));
        assert_eq!(parse_idle_minutes("0"), Ok(0), "0 turns the idle lock off");
        assert_eq!(parse_idle_minutes("1440"), Ok(1440));
        // These used to be saved as 15 without a word.
        for bad in ["", "abc", "1.5", "-3", "1441", "99999999999"] {
            assert!(parse_idle_minutes(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn highlight_colour_must_be_six_hex_digits() {
        assert_eq!(parse_hex_colour("").as_deref(), Ok("#f87171"));
        assert_eq!(parse_hex_colour(" #F87171 ").as_deref(), Ok("#f87171"));
        assert_eq!(parse_hex_colour("00ff00").as_deref(), Ok("#00ff00"));
        for bad in ["red", "#fff", "#gggggg", "#1234567", "\u{e9}\u{e9}\u{e9}"] {
            assert!(parse_hex_colour(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn locking_empties_what_was_typed_into_a_dialog() {
        let mut st = SettingsModalState::new(true, String::new());
        st.lock_new_passcode = "correct horse".into();
        st.lock_confirm_passcode = "correct horse".into();
        st.sync_webdav_pass = "dav".into();
        st.sync_passphrase = "sync".into();
        let mut m = ManagerModal::Settings(Box::new(st));
        m.scrub_secrets();
        let ManagerModal::Settings(st) = &m else {
            unreachable!()
        };
        assert!(st.lock_new_passcode.is_empty() && st.lock_confirm_passcode.is_empty());
        assert!(st.sync_webdav_pass.is_empty() && st.sync_passphrase.is_empty());

        let mut m = ManagerModal::SshKeys(SshKeysModalState {
            gen_passphrase: "a".into(),
            imp_passphrase: "b".into(),
            imp_pem: Some("-----BEGIN OPENSSH PRIVATE KEY-----".into()),
            ..Default::default()
        });
        m.scrub_secrets();
        let ManagerModal::SshKeys(st) = &m else {
            unreachable!()
        };
        assert!(st.gen_passphrase.is_empty() && st.imp_passphrase.is_empty());
        assert_eq!(st.imp_pem, None);

        let mut m = ManagerModal::Export(ExportModalState {
            password: "pw".into(),
            ..ExportModalState::new(&[])
        });
        m.scrub_secrets();
        let ManagerModal::Export(st) = &m else {
            unreachable!()
        };
        assert!(st.password.is_empty());
    }

    #[test]
    fn escape_drops_a_pending_question_before_closing() {
        let mut keys = ManagerModal::SshKeys(SshKeysModalState {
            confirm_delete: Some(("k1".into(), "Delete?".into())),
            ..Default::default()
        });
        assert!(keys.cancel_pending_confirm());
        assert!(
            !keys.cancel_pending_confirm(),
            "nothing left: Escape closes"
        );

        let mut st = SettingsModalState::new(true, String::new());
        st.confirm_disable_lock = true;
        st.confirm_remove_host.ask("example.org:22");
        let mut settings = ManagerModal::Settings(Box::new(st));
        assert!(settings.cancel_pending_confirm());
        assert!(!settings.cancel_pending_confirm());
    }
}
