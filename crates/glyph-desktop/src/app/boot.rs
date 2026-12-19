//! Starting the app: opening the vault, the first window, the local agent API,
//! background watchers, the event subscription, and the desktop preferences.

use super::*;

static PREOPENED_VAULT: Mutex<Option<VaultManager>> = Mutex::new(None);

/// Opens the vault before the UI event loop starts, so that a damaged vault file
/// or a missing encryption key is reported to the user instead of panicking in `boot`.
///
/// `allow_new_key` is only passed after the user chose "Continue with a new key".
pub fn preopen_vault(allow_new_key: bool) -> anyhow::Result<()> {
    let vault = if allow_new_key {
        VaultManager::open_default_with_new_key()?
    } else {
        VaultManager::open_default()?
    };
    *PREOPENED_VAULT.lock().unwrap_or_else(|p| p.into_inner()) = Some(vault);
    Ok(())
}

const SHOW_REQUEST_FILE: &str = "show-request";

/// Called by a second launch: leaves a note that the running instance picks up
/// within a second and answers by showing its main window.
pub fn request_show_from_running_instance() -> Result<(), String> {
    let dir = VaultManager::default_data_dir().map_err(|e| e.to_string())?;
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    std::fs::write(dir.join(SHOW_REQUEST_FILE), b"show").map_err(|e| e.to_string())
}

/// True when a show request was waiting; the request is consumed.
pub(crate) fn take_show_request(data_dir: &Path) -> bool {
    std::fs::remove_file(data_dir.join(SHOW_REQUEST_FILE)).is_ok()
}

/// Background watchers that live as long as the app: the show request of a
/// second launch, and changes other processes make to the vault file.
fn spawn_background_watchers(
    data_dir: PathBuf,
    vault: Arc<Mutex<VaultManager>>,
    access: ApiAccessControl,
) {
    // A request left over from before this start is not for this instance.
    let _ = take_show_request(&data_dir);
    tokio::spawn(async move {
        let bus = app_bus_sender();
        let mut ticks: u32 = 0;
        loop {
            tokio::time::sleep(Duration::from_millis(700)).await;
            ticks = ticks.wrapping_add(1);
            let dir = data_dir.clone();
            let show = tokio::task::spawn_blocking(move || take_show_request(&dir))
                .await
                .unwrap_or(false);
            if show && bus.send(BusEvent::ShowRequested).is_err() {
                break;
            }
            // Every ~5 s, and never while the app lock is on: a locked app must
            // not act on vault data from any background path.
            if ticks.is_multiple_of(7) && !access.is_locked() {
                let vault = Arc::clone(&vault);
                let changed = tokio::task::spawn_blocking(move || {
                    // Skip a round rather than wait behind a long vault operation.
                    match vault.try_lock() {
                        Ok(mut v) => v.refresh().unwrap_or_else(|e| {
                            log::warn!("Could not check the vault file for changes: {e:#}");
                            false
                        }),
                        Err(_) => false,
                    }
                })
                .await
                .unwrap_or(false);
                if changed && bus.send(BusEvent::VaultChangedOnDisk).is_err() {
                    break;
                }
            }
        }
    });
}

static API_HANDLE: OnceLock<Mutex<Option<LocalApiHandle>>> = OnceLock::new();

pub(super) fn api_handle_cell() -> &'static Mutex<Option<LocalApiHandle>> {
    API_HANDLE.get_or_init(|| Mutex::new(None))
}

pub(crate) fn effective_api_port() -> u16 {
    std::env::var("GLYPH_API_PORT")
        .ok()
        .and_then(|s| s.trim().parse::<u16>().ok())
        .filter(|&p| p > 0)
        .unwrap_or(DEFAULT_API_PORT)
}

pub(crate) fn effective_mcp_token_path() -> anyhow::Result<PathBuf> {
    if let Ok(raw) = std::env::var("GLYPH_MCP_TOKEN_FILE") {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            return Ok(PathBuf::from(trimmed));
        }
    }
    default_mcp_token_path()
}

fn start_local_api_task(
    vault: Arc<Mutex<VaultManager>>,
    sessions: Arc<AsyncMutex<HashMap<String, SshSession>>>,
    access: ApiAccessControl,
) -> Task<Message> {
    Task::perform(
        async move {
            let token_path = effective_mcp_token_path().map_err(|e| e.to_string())?;
            let (ui_tx, mut ui_rx) = mpsc::unbounded_channel::<ApiUiEvent>();
            let bus = app_bus_sender();
            tokio::spawn(async move {
                while let Some(ev) = ui_rx.recv().await {
                    let _ = bus.send(BusEvent::Api(ev));
                }
            });

            let controller = Arc::new(LocalVaultApiController::new(
                vault,
                sessions,
                Some(ui_tx),
                access.clone(),
            ));
            let addr = SocketAddr::from(([127, 0, 0, 1], effective_api_port()));
            // A new token for every run: one that leaked stops working at the next start.
            let handle = start_local_api_with_rotated_token(addr, &token_path, controller, access)
                .await
                .map_err(|e| e.to_string())?;
            let bound_port = handle.addr().port();
            if let Ok(mut guard) = api_handle_cell().lock() {
                *guard = Some(handle);
            }
            Ok(bound_port)
        },
        Message::LocalApiStarted,
    )
}

/// Small choices of the desktop app that are not part of the vault.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub(crate) struct DesktopPrefs {
    /// Ask GitHub for a newer release a few seconds after start.
    pub(crate) check_updates_on_startup: bool,
    /// Download operating-system icons from the devicon CDN.
    pub(crate) fetch_os_icons: bool,
}

impl Default for DesktopPrefs {
    fn default() -> Self {
        Self {
            check_updates_on_startup: true,
            fetch_os_icons: true,
        }
    }
}

impl DesktopPrefs {
    pub(crate) fn path(data_dir: &Path) -> PathBuf {
        data_dir.join("desktop_prefs.json")
    }

    /// A missing or unreadable file means the defaults.
    pub(crate) fn load(data_dir: &Path) -> Self {
        std::fs::read_to_string(Self::path(data_dir))
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    pub(crate) fn save(&self, data_dir: &Path) -> Result<(), String> {
        let body = serde_json::to_string_pretty(self).map_err(|e| e.to_string())?;
        std::fs::write(Self::path(data_dir), body)
            .map_err(|e| format!("Could not save preferences: {e}"))
    }
}

impl GlyphApp {
    pub(super) fn boot() -> (Self, Task<Message>) {
        ensure_rustls_ring_provider();
        let vault_raw = PREOPENED_VAULT
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take()
            .unwrap_or_else(|| {
                VaultManager::open_default().expect("Failed to initialize Glyph encrypted Vault")
            });
        os_logo::set_icon_cache_dir(vault_raw.data_dir().join("os-icons"));
        let data_dir = vault_raw.data_dir().to_path_buf();
        let prefs = DesktopPrefs::load(&data_dir);
        let encryption_available = vault_raw.is_encryption_available();
        let servers = vault_raw.list_servers();
        let ssh_keys = vault_raw.list_ssh_keys();
        let known_hosts = vault_raw.list_known_hosts().to_vec();
        let vault = Arc::new(Mutex::new(vault_raw));
        let api_sessions = Arc::new(AsyncMutex::new(HashMap::new()));
        // Defer NSStatusBar tray setup on macOS until WindowOpened so NSApplication is active first.
        #[cfg(target_os = "macos")]
        let (tray, tray_initialized) = (None, false);
        #[cfg(not(target_os = "macos"))]
        let (tray, tray_initialized) = (TrayManager::init(&servers), true);

        let launched_by_mcp = std::env::var("GLYPH_MCP_AUTOLAUNCH").as_deref() == Ok("1");
        let app_lock_enabled = vault
            .lock()
            .map(|v| v.app_lock_config().enabled)
            .unwrap_or(false);
        // Started by an agent, Glyph normally stays in the tray until the agent opens a
        // server, whose window is then shown. With the app lock on, the API refuses
        // everything until the user unlocks, so the lock screen has to be on screen.
        let (manager_window, manager_visible, show_splash, open_tasks) =
            if launched_by_mcp && !app_lock_enabled {
                (None, false, false, Vec::new())
            } else {
                let (manager_id, open_task) = window::open(manager_window_settings());
                (
                    Some(manager_id),
                    true,
                    !launched_by_mcp,
                    vec![open_task.discard()],
                )
            };

        // First run with agent access settings: an install that already served the
        // agent API (its token file exists) and has an MCP client set up to use it
        // keeps full access, because its owner relies on it. Everyone else, new
        // installs included, starts read-only. The grant is one-time: core records it
        // next to the settings file, so deleting the file later does not repeat it.
        let api_access = match effective_mcp_token_path() {
            Ok(token_path) => {
                let settings_path = agent_access_settings_path(&token_path);
                let existing_install = !settings_path.exists()
                    && token_path.exists()
                    && scan_mcp_clients().iter().any(|c| {
                        matches!(
                            c.status,
                            glyph_core::mcp_config::McpClientStatus::Configured
                                | glyph_core::mcp_config::McpClientStatus::LegacyOutdated
                                | glyph_core::mcp_config::McpClientStatus::OldLocation
                        )
                    });
                ApiAccessControl::from_settings_file(settings_path, existing_install)
            }
            Err(e) => {
                log::warn!("Agent access settings unavailable, using read-only: {e:#}");
                ApiAccessControl::new(AgentAccessSettings::default())
            }
        };
        // Set before the API task can run, so a locked app never answers a request.
        api_access.set_locked(app_lock_enabled);
        let api_task = start_local_api_task(
            Arc::clone(&vault),
            Arc::clone(&api_sessions),
            api_access.clone(),
        );

        let mut logger = ActivityLoggerState::default();
        logger.push(
            LogLevel::Info,
            "App",
            if launched_by_mcp {
                format!("Glyph v{APP_VERSION} started by MCP auto-launch")
            } else {
                format!("Glyph v{APP_VERSION} started")
            },
        );

        let mut app = Self {
            vault,
            api_sessions,
            servers,
            ssh_keys,
            known_hosts,
            tray,
            tray_initialized,
            groups: Vec::new(),
            identities: Vec::new(),
            snippet_packages: Vec::new(),
            highlight_rules: Vec::new(),
            compiled_highlights: Vec::new(),
            app_lock_cfg: glyph_core::models::AppLockConfig::default(),
            manager_window,
            manager_size: Size::new(1200.0, 800.0),
            manager_visible,
            manager_search: String::new(),
            selected_group_filter: None,
            selected_tag_filter: None,
            show_splash,
            splash_started_at: None,
            splash_alpha: if show_splash { 1.0 } else { 0.0 },
            boot_tick_count: 0,
            disconnect_banner: None,
            form: None,
            modal: None,
            host_modal: None,
            host_modal_window: None,
            palette: crate::ui::palette::CommandPaletteState::default(),
            logger,
            focused_window: manager_window,
            launched_by_mcp,
            api_access,
            api_start_error: None,
            locked: false,
            lock_screen: crate::ui::lock_screen::LockScreenState::default(),
            last_activity: Instant::now(),
            connect_started_at: None,
            server_windows: BTreeMap::new(),
            quick_windows: BTreeMap::new(),
            transfer_cancels: HashMap::new(),
            updater: AppUpdateState::default(),
            update_cancel: None,
            is_quitting: false,
            pending_connect: None,
            prefs,
            data_dir: data_dir.clone(),
            encryption_available,
            clipboard_secret: None,
        };
        app.reload_groups_identities_and_rules();
        app.locked = app.app_lock_cfg.enabled;
        app.api_access.set_locked(app.locked);
        if let Some(tray) = &app.tray {
            tray.set_locked(app.locked);
        }
        spawn_background_watchers(data_dir, Arc::clone(&app.vault), app.api_access.clone());
        app.trigger_os_icon_fetches(app.servers.iter().map(|s| s.os.as_deref()).collect());

        let mcp_bin = glyph_core::mcp_config::resolve_mcp_binary_path();
        let migrated = glyph_core::mcp_config::migrate_legacy_mcp_clients(&mcp_bin);
        if !migrated.is_empty() {
            log::info!(
                "Auto-migrated {} legacy v2 MCP client config(s) to {}",
                migrated.len(),
                mcp_bin.display()
            );
            app.logger.push(
                LogLevel::Success,
                "MCP",
                format!("Migrated {} legacy v2 MCP client config(s)", migrated.len()),
            );
        }

        // An update helper runs after the app has quit; if it failed, this is where the user hears of it.
        if let Some(failure) = glyph_core::updater::take_last_update_failure() {
            log::error!("Previous update attempt: {failure}");
            // The activity log alone is easy to miss; the banner is on the main window.
            app.disconnect_banner = Some(format!(
                "The last update did not install: {failure}. Glyph is still on v{APP_VERSION}."
            ));
            app.logger.push(LogLevel::Error, "Updater", failure);
        }

        let mut startup_tasks = open_tasks;
        startup_tasks.push(api_task);
        if app.prefs.check_updates_on_startup
            && std::env::var("GLYPH_DISABLE_AUTO_UPDATE").as_deref() != Ok("1")
        {
            startup_tasks.push(startup_update_check_task());
        }
        (app, Task::batch(startup_tasks))
    }

    pub(super) fn subscription(&self) -> Subscription<Message> {
        let tick_ms = if self.show_splash { 50 } else { 120 };
        Subscription::batch([
            Subscription::run(bus_stream).map(Message::Bus),
            window::close_requests().map(Message::WindowCloseRequested),
            iced::time::every(Duration::from_millis(tick_ms)).map(|_| Message::Tick),
            iced::event::listen_with(|ev, _status, wid| match ev {
                iced::Event::Window(window::Event::Opened { .. }) => {
                    Some(Message::WindowOpened(wid))
                }
                iced::Event::Window(window::Event::Focused) => Some(Message::WindowFocused(wid)),
                iced::Event::Window(window::Event::Unfocused) => {
                    Some(Message::WindowUnfocused(wid))
                }
                iced::Event::Window(window::Event::Resized(size)) => {
                    Some(Message::WindowResized(wid, size))
                }
                iced::Event::Window(window::Event::FileHovered(_)) => {
                    Some(Message::FileHovered(wid))
                }
                iced::Event::Window(window::Event::FileDropped(path)) => {
                    Some(Message::FileDropped(wid, path))
                }
                iced::Event::Window(window::Event::FilesHoveredLeft) => {
                    Some(Message::FilesHoveredLeft(wid))
                }
                iced::Event::Mouse(iced::mouse::Event::ButtonPressed(_)) => {
                    Some(Message::UserActivity)
                }
                iced::Event::Keyboard(iced::keyboard::Event::KeyPressed {
                    key, modifiers, ..
                }) => {
                    if modifiers.command() {
                        if let iced::keyboard::Key::Character(c) = &key {
                            if c.eq_ignore_ascii_case("l") && modifiers.shift() {
                                return Some(Message::ToggleLogger);
                            }
                            if c.eq_ignore_ascii_case("k") {
                                return Some(Message::TogglePalette);
                            }
                            if c.eq_ignore_ascii_case("s") && !modifiers.shift() && !modifiers.alt()
                            {
                                return Some(Message::SaveShortcut(wid));
                            }
                        }
                    }
                    match key {
                        iced::keyboard::Key::Named(iced::keyboard::key::Named::Escape) => {
                            Some(Message::GlobalEscape(wid))
                        }
                        iced::keyboard::Key::Named(iced::keyboard::key::Named::Tab)
                            if !modifiers.command() && !modifiers.alt() =>
                        {
                            Some(Message::FocusStep(wid, !modifiers.shift()))
                        }
                        iced::keyboard::Key::Named(iced::keyboard::key::Named::ArrowUp) => {
                            Some(Message::PaletteKeyNav(false))
                        }
                        iced::keyboard::Key::Named(iced::keyboard::key::Named::ArrowDown) => {
                            Some(Message::PaletteKeyNav(true))
                        }
                        _ => None,
                    }
                }
                _ => None,
            }),
        ])
    }

    pub(crate) fn trigger_os_icon_fetches(&self, os_list: Vec<Option<&str>>) {
        let mut slugs = Vec::new();
        for os in os_list.into_iter().flatten() {
            if let Some(slug) = os_logo::needs_fetch(os, self.prefs.fetch_os_icons) {
                slugs.push(slug);
            }
        }
        for slug in slugs {
            tokio::spawn(async move {
                if let Some(bytes) = os_logo::fetch_devicon_svg(&slug).await {
                    let _ = app_bus_sender().send(BusEvent::OsIconFetched(slug, bytes));
                }
            });
        }
    }

    pub(crate) fn refresh_vault_cache(&mut self) {
        let (servers, ssh_keys, known_hosts) = self.with_vault(|v| {
            (
                v.list_servers(),
                v.list_ssh_keys(),
                v.list_known_hosts().to_vec(),
            )
        });
        self.servers = servers;
        self.ssh_keys = ssh_keys;
        self.known_hosts = known_hosts;
        self.trigger_os_icon_fetches(self.servers.iter().map(|s| s.os.as_deref()).collect());
        if let Some(tray) = &mut self.tray {
            tray.update_servers(&self.servers);
        }
        self.reload_groups_identities_and_rules();
    }

    /// Applies a change to the agent access settings, saves it, and refreshes the
    /// open settings modal. The API uses the new value from the next request on.
    pub(super) fn change_agent_access(&mut self, change: impl FnOnce(&mut AgentAccessSettings)) {
        let mut settings = self.api_access.settings();
        change(&mut settings);
        let result = self.api_access.update_settings(settings);
        match &result {
            Ok(()) => {
                let now = self.api_access.settings();
                self.logger.push(
                    LogLevel::Info,
                    "MCP",
                    format!("Agent access set to {}", now.mode.as_str()),
                );
            }
            Err(e) => log::warn!("Could not save agent access settings: {e:#}"),
        }
        if let Some(ManagerModal::Settings(st)) = &mut self.modal {
            st.agent_access = self.api_access.settings();
            st.agent_access_error = match result {
                Ok(()) => self.api_access.settings_error(),
                Err(e) => Some(format!("Could not save agent access settings: {e:#}")),
            };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn desktop_prefs_default_to_current_behaviour_and_read_old_files() {
        assert_eq!(
            DesktopPrefs::default(),
            DesktopPrefs {
                check_updates_on_startup: true,
                fetch_os_icons: true
            }
        );
        // A file written before a setting existed keeps the default for it.
        let partial: DesktopPrefs =
            serde_json::from_str(r#"{"checkUpdatesOnStartup":false}"#).expect("parses");
        assert!(!partial.check_updates_on_startup);
        assert!(partial.fetch_os_icons);
        let empty: DesktopPrefs = serde_json::from_str("{}").expect("parses");
        assert_eq!(empty, DesktopPrefs::default());

        let dir = std::env::temp_dir().join(format!("glyph-prefs-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        // No file yet: defaults.
        assert_eq!(DesktopPrefs::load(&dir), DesktopPrefs::default());
        let off = DesktopPrefs {
            check_updates_on_startup: false,
            fetch_os_icons: false,
        };
        off.save(&dir).expect("saves");
        assert_eq!(DesktopPrefs::load(&dir), off);
        // A damaged file falls back to the defaults instead of failing the start.
        std::fs::write(DesktopPrefs::path(&dir), b"not json").expect("write");
        assert_eq!(DesktopPrefs::load(&dir), DesktopPrefs::default());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn show_request_is_consumed_once() {
        let dir = std::env::temp_dir().join(format!("glyph-show-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        assert!(!take_show_request(&dir), "nothing was requested yet");
        std::fs::write(dir.join(SHOW_REQUEST_FILE), b"show").expect("write");
        assert!(take_show_request(&dir));
        assert!(!take_show_request(&dir), "a request is answered once");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn api_port_and_token_path_come_from_the_environment_when_set() {
        // Read-only check of the fallbacks: no variable is changed, so tests
        // running in parallel are not affected.
        if std::env::var("GLYPH_API_PORT").is_err() {
            assert_eq!(effective_api_port(), DEFAULT_API_PORT);
        }
        if std::env::var("GLYPH_MCP_TOKEN_FILE").is_err() {
            if let (Ok(a), Ok(b)) = (effective_mcp_token_path(), default_mcp_token_path()) {
                assert_eq!(a, b);
            }
        }
    }
}
