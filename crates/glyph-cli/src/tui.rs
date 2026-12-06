use crate::self_update::{APP_VERSION, GLYPH_REPO};
use crate::ssh_client::{
    establish_connection, plan_connection, run_interactive_shell, HostKeyPolicy,
    STATS_UNSUPPORTED_MESSAGE,
};
use crate::vault_ops::open_unlocked_vault;
use anyhow::{anyhow, Result};
use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use crossterm::execute;
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use glyph_core::containers::{ContainerAction, ContainerSummary};
use glyph_core::models::{AuthMethod, ServerSummary, TelemetrySnapshot};
use glyph_core::ssh::SshSession;
use glyph_core::telemetry::{telemetry_unsupported, TelemetryTracker};
use glyph_core::ui_prefs::{
    read_ui_launch_mode, spawn_desktop_gui, write_ui_launch_mode, UiLaunchMode,
};
use glyph_core::updater::{fetch_latest_release, is_newer_version};
use glyph_core::vault::VaultManager;
use glyph_core::zerotier;
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{
    Block, BorderType, Borders, Gauge, List, ListItem, ListState, Paragraph, Row, Table,
    TableState, Wrap,
};
use ratatui::{Frame, Terminal};
use std::io::{self, Stdout, Write};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

/// The vault is opened (and its app lock answered) once, before the full-screen UI starts,
/// and then shared with the background connections. Nothing may prompt on the terminal
/// while the UI owns it.
type SharedVault = Arc<Mutex<VaultManager>>;

fn lock_vault(vault: &SharedVault) -> Result<MutexGuard<'_, VaultManager>> {
    vault
        .lock()
        .map_err(|_| anyhow!("The vault is unavailable after an internal error; restart Glyph."))
}

/// Number of log lines fetched for the container log view.
const CONTAINER_LOG_TAIL: u32 = 500;

/// A container action that changes a running service and waits for the `y` key.
#[derive(Debug, Clone, PartialEq, Eq)]
struct PendingContainerAction {
    action: ContainerAction,
    container_id: String,
    container_name: String,
}

const BG_DARK: Color = Color::Rgb(15, 17, 26);
const BG_PANEL: Color = Color::Rgb(22, 26, 39);
const BORDER_DIM: Color = Color::Rgb(54, 61, 88);
const BRAND_INDIGO: Color = Color::Rgb(99, 102, 241);
const TEXT_PRIMARY: Color = Color::Rgb(236, 240, 250);
const TEXT_MUTED: Color = Color::Rgb(140, 149, 175);
const GREEN: Color = Color::Rgb(52, 211, 153);
const AMBER: Color = Color::Rgb(251, 191, 36);
const RED: Color = Color::Rgb(248, 113, 113);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RightPane {
    Details,
    Stats,
    Containers,
}

enum BgMsg {
    Connected {
        server_id: String,
        session: SshSession,
        os: Option<String>,
    },
    ConnectFailed {
        server_id: String,
        error: String,
    },
    StatsUpdated {
        server_id: String,
        raw: String,
    },
    StatsFailed {
        server_id: String,
        error: String,
    },
    ContainersLoaded {
        server_id: String,
        list: Vec<ContainerSummary>,
    },
    ContainersFailed {
        server_id: String,
        error: String,
    },
    DockerActionResult(String),
    DockerLogs {
        container: String,
        logs: String,
    },
    UpdateChecked(Result<Option<String>, String>),
}

struct TuiTerminal {
    terminal: Terminal<CrosstermBackend<Stdout>>,
}

impl TuiTerminal {
    fn enter() -> Result<Self> {
        enable_raw_mode()?;
        let mut stdout = io::stdout();
        execute!(stdout, EnterAlternateScreen)?;
        let backend = CrosstermBackend::new(stdout);
        let mut terminal = Terminal::new(backend)?;
        terminal.clear()?;
        Ok(Self { terminal })
    }
}

impl Drop for TuiTerminal {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
        let _ = execute!(self.terminal.backend_mut(), LeaveAlternateScreen);
        let _ = self.terminal.show_cursor();
    }
}

struct AppState {
    servers: Vec<ServerSummary>,
    filtered_indices: Vec<usize>,
    list_state: ListState,
    search_mode: bool,
    search_query: String,
    pane: RightPane,
    zt_node_id: Option<String>,
    status_msg: String,
    update_banner: Option<String>,

    active_server_id: Option<String>,
    active_session: Option<SshSession>,
    connecting_server_id: Option<String>,
    tracker: TelemetryTracker,
    last_stats: Option<TelemetrySnapshot>,
    last_stat_poll: Instant,
    stats_inflight: bool,

    containers: Vec<ContainerSummary>,
    container_state: TableState,
    containers_inflight: bool,
    container_logs: Option<(String, String)>,
    /// How many lines the log view is scrolled up from its end.
    log_scroll: usize,
    /// Stop or restart waiting for confirmation.
    pending_action: Option<PendingContainerAction>,
    /// The server has no Linux statistics tools; shown instead of a panel of zeros.
    stats_unsupported: bool,
}

impl AppState {
    fn new(servers: Vec<ServerSummary>) -> Self {
        let mut s = Self {
            servers,
            filtered_indices: Vec::new(),
            list_state: ListState::default(),
            search_mode: false,
            search_query: String::new(),
            pane: RightPane::Details,
            zt_node_id: zerotier::local_node_id_if_known(),
            status_msg: "Ready — Enter:SSH, s:Stats, d:Docker, g:Open Desktop GUI.".to_string(),
            update_banner: None,
            active_server_id: None,
            active_session: None,
            connecting_server_id: None,
            tracker: TelemetryTracker::new(),
            last_stats: None,
            last_stat_poll: Instant::now() - Duration::from_secs(10),
            stats_inflight: false,
            containers: Vec::new(),
            container_state: TableState::default(),
            containers_inflight: false,
            container_logs: None,
            log_scroll: 0,
            pending_action: None,
            stats_unsupported: false,
        };
        s.rebuild_filter();
        s
    }

    fn rebuild_filter(&mut self) {
        let prev_id = self.selected_server().map(|s| s.id.clone());
        let q = self.search_query.trim().to_ascii_lowercase();
        self.filtered_indices = self
            .servers
            .iter()
            .enumerate()
            .filter(|(_, s)| {
                if q.is_empty() {
                    return true;
                }
                s.name.to_ascii_lowercase().contains(&q)
                    || s.host.to_ascii_lowercase().contains(&q)
                    || s.username.to_ascii_lowercase().contains(&q)
                    || s.tags.iter().any(|t| t.to_ascii_lowercase().contains(&q))
                    || s.zerotier.to_ascii_lowercase().contains(&q)
            })
            .map(|(i, _)| i)
            .collect();

        if self.filtered_indices.is_empty() {
            self.list_state.select(None);
        } else if let Some(pid) = prev_id {
            let pos = self
                .filtered_indices
                .iter()
                .position(|&idx| self.servers[idx].id == pid)
                .unwrap_or(0);
            self.list_state.select(Some(pos));
        } else {
            self.list_state.select(Some(0));
        }
    }

    fn selected_server(&self) -> Option<&ServerSummary> {
        let sel = self.list_state.selected()?;
        let idx = *self.filtered_indices.get(sel)?;
        self.servers.get(idx)
    }

    fn move_selection(&mut self, delta: isize) {
        if self.filtered_indices.is_empty() {
            self.list_state.select(None);
            return;
        }
        let len = self.filtered_indices.len() as isize;
        let cur = self.list_state.selected().unwrap_or(0) as isize;
        let next = (cur + delta).clamp(0, len - 1) as usize;
        if self.list_state.selected() != Some(next) {
            self.list_state.select(Some(next));
            self.on_server_selection_changed();
        }
    }

    fn on_server_selection_changed(&mut self) {
        self.container_logs = None;
        self.log_scroll = 0;
        self.pending_action = None;
        let sel_id = self.selected_server().map(|s| s.id.clone());
        if sel_id != self.active_server_id {
            self.disconnect_background_session();
        }
    }

    fn disconnect_background_session(&mut self) {
        if let Some(sess) = self.active_session.take() {
            tokio::spawn(async move {
                sess.disconnect().await;
            });
        }
        self.active_server_id = None;
        self.connecting_server_id = None;
        self.last_stats = None;
        self.stats_inflight = false;
        self.containers.clear();
        self.container_state.select(None);
        self.containers_inflight = false;
        self.container_logs = None;
        self.log_scroll = 0;
        self.pending_action = None;
        self.stats_unsupported = false;
        self.tracker = TelemetryTracker::new();
    }

    fn scroll_logs(&mut self, delta: isize) {
        let total = self
            .container_logs
            .as_ref()
            .map_or(0, |(_, logs)| logs.lines().count());
        let next = self.log_scroll as isize + delta;
        self.log_scroll = next.clamp(0, total as isize) as usize;
    }
}

pub async fn run() -> Result<()> {
    // Opened once, here, while the terminal is still an ordinary one: this is the only
    // place the app lock passcode is asked for.
    let vault = open_unlocked_vault()?;
    // Effective port and username for display (a host in a group may store port 0).
    let servers = vault.list_servers_effective();
    let vault: SharedVault = Arc::new(Mutex::new(vault));

    let orig_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let _ = disable_raw_mode();
        let _ = execute!(io::stdout(), LeaveAlternateScreen);
        orig_hook(info);
    }));

    let mut term_guard = Some(TuiTerminal::enter()?);
    let mut app = AppState::new(servers);
    let (bg_tx, mut bg_rx) = mpsc::unbounded_channel::<BgMsg>();

    // Silent background update check on TUI startup
    {
        let tx = bg_tx.clone();
        tokio::spawn(async move {
            match fetch_latest_release(GLYPH_REPO, None).await {
                Ok(rel) if is_newer_version(APP_VERSION, &rel.version) => {
                    let _ = tx.send(BgMsg::UpdateChecked(Ok(Some(rel.version))));
                }
                Ok(_) => {
                    let _ = tx.send(BgMsg::UpdateChecked(Ok(None)));
                }
                Err(e) => {
                    let _ = tx.send(BgMsg::UpdateChecked(Err(e.to_string())));
                }
            }
        });
    }

    loop {
        while let Ok(msg) = bg_rx.try_recv() {
            handle_bg_msg(&mut app, msg, &bg_tx);
        }

        // Poll background Stats / Containers if requested for active server
        maybe_trigger_pane_work(&mut app, &vault, &bg_tx);

        if let Some(ref mut tg) = term_guard {
            tg.terminal.draw(|f| draw_ui(f, &mut app))?;
        }

        if event::poll(Duration::from_millis(80))? {
            if let Event::Key(kev) = event::read()? {
                if kev.kind == KeyEventKind::Release {
                    continue;
                }
                match handle_key(&mut app, kev, &bg_tx) {
                    KeyOutcome::Continue => {}
                    KeyOutcome::Quit => break,
                    KeyOutcome::OpenSsh(server_id) => {
                        app.disconnect_background_session();
                        drop(term_guard.take());
                        println!("\nConnecting via Glyph SSH...");

                        // The full-screen UI is gone, so an unknown host key can be shown
                        // and confirmed here. The vault lock is never held while waiting
                        // on the network.
                        let connect_res: Result<()> = async {
                            let plan = {
                                let mut v = lock_vault(&vault)?;
                                v.refresh()?;
                                plan_connection(&v, &server_id, None, None, None)?
                            };
                            let (conn, record) =
                                establish_connection(plan, HostKeyPolicy::Prompt, true).await?;
                            {
                                let mut v = lock_vault(&vault)?;
                                for problem in record.save(&mut v) {
                                    eprintln!("Warning: {problem}");
                                }
                            }
                            run_interactive_shell(conn).await
                        }
                        .await;

                        let err_note = connect_res.err().map(|e| format!("{e:#}"));
                        if let Some(ref msg) = err_note {
                            eprintln!("\nConnection error: {msg}");
                            eprint!("Press Enter to return to Glyph TUI...");
                            let _ = io::stderr().flush();
                            let mut dummy = String::new();
                            let _ = io::stdin().read_line(&mut dummy);
                        }

                        // Refresh servers after SSH (OS / known_hosts may have updated)
                        let reloaded = lock_vault(&vault).and_then(|mut v| {
                            v.refresh()?;
                            Ok(v.list_servers_effective())
                        });
                        let reload_note = match reloaded {
                            Ok(servers) => {
                                app.servers = servers;
                                app.zt_node_id = zerotier::local_node_id_if_known();
                                app.rebuild_filter();
                                None
                            }
                            Err(e) => Some(format!("{e:#}")),
                        };
                        app.status_msg = match (err_note, reload_note) {
                            (Some(msg), _) => format!("Error: {msg}"),
                            (None, Some(msg)) => format!(
                                "SSH session ended, but the server list could not be reloaded: {msg}"
                            ),
                            (None, None) => "SSH session ended cleanly.".to_string(),
                        };
                        term_guard = Some(TuiTerminal::enter()?);
                    }
                }
            }
        }
    }

    app.disconnect_background_session();
    drop(term_guard);
    Ok(())
}

enum KeyOutcome {
    Continue,
    Quit,
    OpenSsh(String),
}

fn handle_key(
    app: &mut AppState,
    kev: KeyEvent,
    bg_tx: &mpsc::UnboundedSender<BgMsg>,
) -> KeyOutcome {
    if kev.modifiers.contains(KeyModifiers::CONTROL) && kev.code == KeyCode::Char('c') {
        return KeyOutcome::Quit;
    }

    // A stop or restart is waiting: only `y` runs it, every other key cancels it and
    // does nothing else.
    if let Some(pending) = app.pending_action.take() {
        if matches!(kev.code, KeyCode::Char('y' | 'Y')) {
            run_docker_action(app, pending, bg_tx);
        } else {
            app.status_msg = format!(
                "Cancelled: {} was not {}.",
                pending.container_name,
                past_tense(pending.action)
            );
        }
        return KeyOutcome::Continue;
    }

    if app.container_logs.is_some() {
        let scrolled = match kev.code {
            KeyCode::Up | KeyCode::Char('k') => Some(1),
            KeyCode::Down | KeyCode::Char('j') => Some(-1),
            KeyCode::PageUp => Some(20),
            KeyCode::PageDown => Some(-20),
            KeyCode::Home => Some(isize::MAX / 2),
            KeyCode::End => Some(isize::MIN / 2),
            _ => None,
        };
        if let Some(delta) = scrolled {
            app.scroll_logs(delta);
            return KeyOutcome::Continue;
        }
    }

    if app.search_mode {
        match kev.code {
            KeyCode::Esc | KeyCode::Enter => {
                app.search_mode = false;
            }
            KeyCode::Backspace => {
                app.search_query.pop();
                app.rebuild_filter();
                app.on_server_selection_changed();
            }
            KeyCode::Char(c) => {
                app.search_query.push(c);
                app.rebuild_filter();
                app.on_server_selection_changed();
            }
            _ => {}
        }
        return KeyOutcome::Continue;
    }

    match kev.code {
        KeyCode::Char('q') => return KeyOutcome::Quit,
        KeyCode::Esc => {
            if app.container_logs.is_some() {
                app.container_logs = None;
                app.log_scroll = 0;
            } else if !app.search_query.is_empty() {
                app.search_query.clear();
                app.rebuild_filter();
                app.on_server_selection_changed();
            } else if app.pane != RightPane::Details {
                app.pane = RightPane::Details;
            } else {
                return KeyOutcome::Quit;
            }
        }
        KeyCode::Char('/') => {
            app.search_mode = true;
        }
        KeyCode::Up | KeyCode::Char('k') => {
            if app.pane == RightPane::Containers
                && !app.containers.is_empty()
                && kev.modifiers.contains(KeyModifiers::SHIFT)
            {
                move_container_sel(app, -1);
            } else {
                app.move_selection(-1);
            }
        }
        KeyCode::Down | KeyCode::Char('j') => {
            if app.pane == RightPane::Containers
                && !app.containers.is_empty()
                && kev.modifiers.contains(KeyModifiers::SHIFT)
            {
                move_container_sel(app, 1);
            } else {
                app.move_selection(1);
            }
        }
        KeyCode::Char('n') if app.pane == RightPane::Containers => move_container_sel(app, 1),
        KeyCode::Char('p') if app.pane == RightPane::Containers => move_container_sel(app, -1),
        KeyCode::Enter => {
            if let Some(srv) = app.selected_server() {
                return KeyOutcome::OpenSsh(srv.id.clone());
            }
        }
        KeyCode::Char('s') => {
            app.pane = RightPane::Stats;
            app.container_logs = None;
            app.stats_unsupported = false;
            app.last_stat_poll = Instant::now() - Duration::from_secs(10);
        }
        KeyCode::Char('d') => {
            app.pane = RightPane::Containers;
            app.container_logs = None;
            if let Some(srv) = app.selected_server().cloned() {
                if app.active_server_id.as_deref() == Some(srv.id.as_str()) {
                    trigger_containers_refresh(app, &srv.id, bg_tx);
                }
            }
        }
        KeyCode::Char('i') => {
            app.pane = RightPane::Details;
            app.container_logs = None;
        }
        KeyCode::Char('R') => {
            if let Some(srv) = app.selected_server().cloned() {
                if app.active_server_id.as_deref() == Some(srv.id.as_str()) {
                    match app.pane {
                        RightPane::Stats => {
                            app.stats_unsupported = false;
                            app.last_stat_poll = Instant::now() - Duration::from_secs(10);
                        }
                        RightPane::Containers => trigger_containers_refresh(app, &srv.id, bg_tx),
                        RightPane::Details => {}
                    }
                }
            }
        }
        KeyCode::Char('r') if app.pane == RightPane::Containers => {
            request_docker_action(app, ContainerAction::Restart, bg_tx);
        }
        KeyCode::Char('t') if app.pane == RightPane::Containers => {
            request_docker_action(app, ContainerAction::Start, bg_tx);
        }
        KeyCode::Char('x') if app.pane == RightPane::Containers => {
            request_docker_action(app, ContainerAction::Stop, bg_tx);
        }
        KeyCode::Char('l') if app.pane == RightPane::Containers => {
            trigger_docker_logs(app, bg_tx);
        }
        KeyCode::Char('g') => match spawn_desktop_gui() {
            Ok(path) => {
                app.status_msg = format!(
                    "Launched Desktop GUI ({}) — press q to close TUI or keep both open.",
                    path.display()
                );
            }
            Err(e) => {
                app.status_msg = format!("Desktop GUI: {e}");
            }
        },
        KeyCode::Char('G') => {
            let next = match read_ui_launch_mode() {
                UiLaunchMode::DesktopGui => UiLaunchMode::TerminalTui,
                UiLaunchMode::TerminalTui => UiLaunchMode::DesktopGui,
            };
            match write_ui_launch_mode(next) {
                Ok(_) => {
                    app.status_msg = format!("Default launch mode set to: {}", next.label());
                }
                Err(e) => {
                    app.status_msg = format!("Failed saving launch mode: {e}");
                }
            }
        }
        KeyCode::Char('u') => {
            app.status_msg = "Checking GitHub Releases for updates...".to_string();
            let tx = bg_tx.clone();
            tokio::spawn(async move {
                match fetch_latest_release(GLYPH_REPO, None).await {
                    Ok(rel) if is_newer_version(APP_VERSION, &rel.version) => {
                        let _ = tx.send(BgMsg::UpdateChecked(Ok(Some(rel.version))));
                    }
                    Ok(_) => {
                        let _ = tx.send(BgMsg::UpdateChecked(Ok(None)));
                    }
                    Err(e) => {
                        let _ = tx.send(BgMsg::UpdateChecked(Err(e.to_string())));
                    }
                }
            });
        }
        _ => {}
    }

    KeyOutcome::Continue
}

fn move_container_sel(app: &mut AppState, delta: isize) {
    if app.containers.is_empty() {
        app.container_state.select(None);
        return;
    }
    let len = app.containers.len() as isize;
    let cur = app.container_state.selected().unwrap_or(0) as isize;
    let next = (cur + delta).clamp(0, len - 1) as usize;
    app.container_state.select(Some(next));
}

fn maybe_trigger_pane_work(
    app: &mut AppState,
    vault: &SharedVault,
    bg_tx: &mpsc::UnboundedSender<BgMsg>,
) {
    if app.pane == RightPane::Details {
        return;
    }
    let Some(srv) = app.selected_server().cloned() else {
        return;
    };

    if app.active_server_id.as_deref() != Some(srv.id.as_str()) {
        if app.connecting_server_id.as_deref() == Some(srv.id.as_str()) {
            return;
        }
        app.connecting_server_id = Some(srv.id.clone());
        app.status_msg = format!("Connecting telemetry/Docker channel to {}...", srv.name);
        let tx = bg_tx.clone();
        let sid = srv.id.clone();
        let vault = Arc::clone(vault);
        tokio::spawn(async move {
            // This runs behind the full-screen UI, so it can neither show a host key nor
            // ask about one: an unknown or changed key is refused, never trusted. The
            // vault was unlocked before the UI started and is not asked for again.
            let res: Result<(SshSession, Option<String>)> = async {
                let plan = {
                    let mut v = lock_vault(&vault)?;
                    v.refresh()?;
                    plan_connection(&v, &sid, None, None, None)?
                };
                let (conn, record) =
                    establish_connection(plan, HostKeyPolicy::RefuseSilently, false).await?;
                {
                    let mut v = lock_vault(&vault)?;
                    // Only the detected OS can be in the record: no key was accepted.
                    let _ = record.save(&mut v);
                }
                Ok((conn.session, conn.os))
            }
            .await;
            match res {
                Ok((session, os)) => {
                    let _ = tx.send(BgMsg::Connected {
                        server_id: sid,
                        session,
                        os,
                    });
                }
                Err(e) => {
                    let _ = tx.send(BgMsg::ConnectFailed {
                        server_id: sid,
                        error: format!("{e:#}"),
                    });
                }
            }
        });
        return;
    }

    match app.pane {
        RightPane::Stats => {
            if !app.stats_inflight
                && !app.stats_unsupported
                && app.last_stat_poll.elapsed() >= Duration::from_secs(3)
            {
                let Some(sess) = app.active_session.clone() else {
                    return;
                };
                app.stats_inflight = true;
                app.last_stat_poll = Instant::now();
                let sid = srv.id.clone();
                let tx = bg_tx.clone();
                tokio::spawn(async move {
                    match sess.telemetry_raw().await {
                        Ok(raw) => {
                            let _ = tx.send(BgMsg::StatsUpdated {
                                server_id: sid,
                                raw,
                            });
                        }
                        Err(e) => {
                            let _ = tx.send(BgMsg::StatsFailed {
                                server_id: sid,
                                error: format!("{e:#}"),
                            });
                        }
                    }
                });
            }
        }
        RightPane::Containers => {
            if !app.containers_inflight && app.containers.is_empty() {
                trigger_containers_refresh(app, &srv.id, bg_tx);
            }
        }
        RightPane::Details => {}
    }
}

fn trigger_containers_refresh(
    app: &mut AppState,
    server_id: &str,
    bg_tx: &mpsc::UnboundedSender<BgMsg>,
) {
    let Some(sess) = app.active_session.clone() else {
        return;
    };
    if app.containers_inflight {
        return;
    }
    app.containers_inflight = true;
    let sid = server_id.to_string();
    let tx = bg_tx.clone();
    tokio::spawn(async move {
        match sess.list_containers().await {
            Ok((_raw, list)) => {
                let _ = tx.send(BgMsg::ContainersLoaded {
                    server_id: sid,
                    list,
                });
            }
            Err(e) => {
                let _ = tx.send(BgMsg::ContainersFailed {
                    server_id: sid,
                    error: format!("{e:#}"),
                });
            }
        }
    });
}

fn past_tense(action: ContainerAction) -> &'static str {
    match action {
        ContainerAction::Start => "started",
        ContainerAction::Stop => "stopped",
        ContainerAction::Restart => "restarted",
    }
}

/// Handles the start / stop / restart keys. Starting a container runs at once; stopping
/// or restarting one interrupts a service, so it is only armed here and runs when the
/// next key is `y`.
fn request_docker_action(
    app: &mut AppState,
    action: ContainerAction,
    bg_tx: &mpsc::UnboundedSender<BgMsg>,
) {
    let Some(idx) = app.container_state.selected() else {
        return;
    };
    let Some(container) = app.containers.get(idx) else {
        return;
    };
    let pending = PendingContainerAction {
        action,
        container_id: container.id.clone(),
        container_name: container.name.clone(),
    };
    if action == ContainerAction::Start {
        run_docker_action(app, pending, bg_tx);
        return;
    }
    app.status_msg = format!(
        "{} container {}? Press y to confirm, any other key to cancel.",
        if action == ContainerAction::Stop {
            "Stop"
        } else {
            "Restart"
        },
        pending.container_name
    );
    app.pending_action = Some(pending);
}

fn run_docker_action(
    app: &mut AppState,
    pending: PendingContainerAction,
    bg_tx: &mpsc::UnboundedSender<BgMsg>,
) {
    let Some(sess) = app.active_session.clone() else {
        app.status_msg = "Not connected to this server any more; nothing was done.".to_string();
        return;
    };
    let PendingContainerAction {
        action,
        container_id,
        container_name,
    } = pending;
    let tx = bg_tx.clone();
    let server_id = app.active_server_id.clone();
    app.status_msg = format!("Running `{}` on {}...", action.as_str(), container_name);
    tokio::spawn(async move {
        match sess.container_action(&container_id, action).await {
            Ok(()) => {
                let _ = tx.send(BgMsg::DockerActionResult(format!(
                    "{} -> {} OK",
                    container_name,
                    action.as_str()
                )));
                if let (Some(sid), Ok((_raw, list))) = (server_id, sess.list_containers().await) {
                    let _ = tx.send(BgMsg::ContainersLoaded {
                        server_id: sid,
                        list,
                    });
                }
            }
            Err(e) => {
                let _ = tx.send(BgMsg::DockerActionResult(format!("Docker error: {e:#}")));
            }
        }
    });
}

fn trigger_docker_logs(app: &mut AppState, bg_tx: &mpsc::UnboundedSender<BgMsg>) {
    let Some(sess) = app.active_session.clone() else {
        return;
    };
    let Some(idx) = app.container_state.selected() else {
        return;
    };
    let Some(container) = app.containers.get(idx).cloned() else {
        return;
    };
    let tx = bg_tx.clone();
    app.status_msg = format!("Fetching logs for {}...", container.name);
    tokio::spawn(async move {
        match sess.container_logs(&container.id, CONTAINER_LOG_TAIL).await {
            Ok(logs) => {
                let _ = tx.send(BgMsg::DockerLogs {
                    container: container.name,
                    logs,
                });
            }
            Err(e) => {
                let _ = tx.send(BgMsg::DockerActionResult(format!("Logs failed: {e:#}")));
            }
        }
    });
}

fn handle_bg_msg(app: &mut AppState, msg: BgMsg, bg_tx: &mpsc::UnboundedSender<BgMsg>) {
    match msg {
        BgMsg::Connected {
            server_id,
            session,
            os,
        } => {
            if app.selected_server().is_some_and(|s| s.id == server_id) {
                app.connecting_server_id = None;
                app.active_server_id = Some(server_id.clone());
                app.active_session = Some(session);
                app.status_msg = format!(
                    "Connected telemetry session (OS: {}).",
                    os.as_deref().unwrap_or("linux")
                );
                app.last_stat_poll = Instant::now() - Duration::from_secs(10);
                if app.pane == RightPane::Containers {
                    trigger_containers_refresh(app, &server_id, bg_tx);
                }
            } else {
                tokio::spawn(async move {
                    session.disconnect().await;
                });
            }
        }
        BgMsg::ConnectFailed { server_id, error } => {
            if app.connecting_server_id.as_deref() == Some(server_id.as_str()) {
                app.connecting_server_id = None;
                app.pane = RightPane::Details;
                app.status_msg = format!("Connect failed: {error}");
            }
        }
        BgMsg::StatsUpdated { server_id, raw } => {
            if app.active_server_id.as_deref() == Some(server_id.as_str()) {
                app.stats_inflight = false;
                if telemetry_unsupported(&raw) {
                    app.stats_unsupported = true;
                    app.last_stats = None;
                    app.status_msg = "Statistics are not available for this server.".to_string();
                } else {
                    app.stats_unsupported = false;
                    app.last_stats = Some(app.tracker.parse(&raw));
                }
            }
        }
        BgMsg::StatsFailed { server_id, error } => {
            if app.active_server_id.as_deref() == Some(server_id.as_str()) {
                app.stats_inflight = false;
                app.status_msg = format!("Telemetry error: {error}");
            }
        }
        BgMsg::ContainersLoaded { server_id, list } => {
            if app.active_server_id.as_deref() == Some(server_id.as_str()) {
                app.containers_inflight = false;
                let count = list.len();
                app.containers = list;
                if count > 0 && app.container_state.selected().is_none() {
                    app.container_state.select(Some(0));
                }
                app.status_msg = format!("Loaded {count} container(s).");
            }
        }
        BgMsg::ContainersFailed { server_id, error } => {
            if app.active_server_id.as_deref() == Some(server_id.as_str()) {
                app.containers_inflight = false;
                app.status_msg = format!("Docker unavailable: {error}");
            }
        }
        BgMsg::DockerActionResult(message) => {
            app.status_msg = message;
        }
        BgMsg::DockerLogs { container, logs } => {
            // Control characters from the container must not reach the local terminal.
            let clean: String = logs
                .chars()
                .filter(|c| *c == '\n' || *c == '\t' || !c.is_control())
                .collect();
            app.container_logs = Some((container, clean.replace('\t', "    ")));
            app.log_scroll = 0;
            app.status_msg =
                "Viewing container logs (Up/Down/PgUp/PgDn/Home/End scroll, Esc closes)."
                    .to_string();
        }
        BgMsg::UpdateChecked(Ok(Some(ver))) => {
            app.update_banner = Some(format!("Update {ver} available (`glyph update`)"));
            app.status_msg = format!("Glyph {ver} is available! Quit TUI and run `glyph update`.");
        }
        BgMsg::UpdateChecked(Ok(None)) => {
            app.update_banner = None;
        }
        BgMsg::UpdateChecked(Err(_)) => {}
    }
}

fn draw_ui(f: &mut Frame, app: &mut AppState) {
    let area = f.area();
    let root = Block::default().style(Style::default().bg(BG_DARK).fg(TEXT_PRIMARY));
    f.render_widget(root, area);

    let outer = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3),
            Constraint::Min(10),
            Constraint::Length(2),
        ])
        .split(area);

    draw_header(f, outer[0], app);

    let cols = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(36), Constraint::Percentage(64)])
        .split(outer[1]);

    draw_server_list(f, cols[0], app);
    draw_right_pane(f, cols[1], app);
    draw_footer(f, outer[2], app);
}

fn draw_header(f: &mut Frame, area: Rect, app: &AppState) {
    let zt_str = app
        .zt_node_id
        .as_deref()
        .map(|id| format!("ZT Node: {id}"))
        .unwrap_or_else(|| "ZT Node: ready".to_string());
    let upd_span = match &app.update_banner {
        Some(msg) => Span::styled(
            format!("  •  {msg}"),
            Style::default().fg(AMBER).add_modifier(Modifier::BOLD),
        ),
        None => Span::styled("", Style::default()),
    };

    let line = Line::from(vec![
        Span::styled(
            format!(" GLYPH v{APP_VERSION} "),
            Style::default()
                .bg(BRAND_INDIGO)
                .fg(Color::White)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            format!("   Hosts: {}   |   {zt_str}", app.servers.len()),
            Style::default().fg(TEXT_MUTED),
        ),
        upd_span,
    ]);

    let hdr = Paragraph::new(line).block(
        Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(BORDER_DIM))
            .style(Style::default().bg(BG_PANEL)),
    );
    f.render_widget(hdr, area);
}

fn draw_server_list(f: &mut Frame, area: Rect, app: &mut AppState) {
    let title = if app.search_mode {
        format!(" Servers [/{}_] ", app.search_query)
    } else if !app.search_query.is_empty() {
        format!(" Servers [filter: {}] ", app.search_query)
    } else {
        " Saved Servers ".to_string()
    };

    let items: Vec<ListItem> = if app.filtered_indices.is_empty() {
        vec![ListItem::new(Line::from(Span::styled(
            "  No matching servers",
            Style::default().fg(TEXT_MUTED),
        )))]
    } else {
        app.filtered_indices
            .iter()
            .map(|&idx| {
                let s = &app.servers[idx];
                let name = if s.name.is_empty() { &s.host } else { &s.name };
                let zt_tag = if s.zerotier.trim().is_empty() {
                    ""
                } else {
                    " [ZT]"
                };
                ListItem::new(vec![
                    Line::from(vec![
                        Span::styled(
                            name.to_string(),
                            Style::default()
                                .fg(TEXT_PRIMARY)
                                .add_modifier(Modifier::BOLD),
                        ),
                        Span::styled(zt_tag, Style::default().fg(GREEN)),
                    ]),
                    Line::from(Span::styled(
                        format!("  {}@{}:{}", s.username, s.host, s.port),
                        Style::default().fg(TEXT_MUTED),
                    )),
                ])
            })
            .collect()
    };

    let list = List::new(items)
        .block(
            Block::default()
                .title(title)
                .borders(Borders::ALL)
                .border_type(BorderType::Rounded)
                .border_style(Style::default().fg(if app.search_mode {
                    BRAND_INDIGO
                } else {
                    BORDER_DIM
                }))
                .style(Style::default().bg(BG_PANEL)),
        )
        .highlight_style(Style::default().bg(Color::Rgb(46, 52, 86)).fg(Color::White))
        .highlight_symbol("▸ ");

    f.render_stateful_widget(list, area, &mut app.list_state);
}

fn draw_right_pane(f: &mut Frame, area: Rect, app: &mut AppState) {
    let Some(srv) = app.selected_server().cloned() else {
        let empty = Paragraph::new(
            "\n  No server selected.\n\n  Run `glyph add --name mybox --host 10.0.0.1 --user root` or `glyph import ssh-config`.",
        )
        .style(Style::default().fg(TEXT_MUTED))
        .block(
            Block::default()
                .title(" Overview ")
                .borders(Borders::ALL)
                .border_type(BorderType::Rounded)
                .border_style(Style::default().fg(BORDER_DIM))
                .style(Style::default().bg(BG_PANEL)),
        );
        f.render_widget(empty, area);
        return;
    };

    match app.pane {
        RightPane::Details => draw_details_pane(f, area, &srv, app),
        RightPane::Stats => draw_stats_pane(f, area, &srv, app),
        RightPane::Containers => draw_containers_pane(f, area, &srv, app),
    }
}

fn draw_details_pane(f: &mut Frame, area: Rect, srv: &ServerSummary, app: &AppState) {
    let auth_label = match srv.auth_method {
        AuthMethod::Password => "Password / Auto-Detect",
        AuthMethod::VaultKey => "Vault SSH Key",
        AuthMethod::KeyFile => "External Key File",
        AuthMethod::Agent => "SSH Agent",
    };
    let zt = if srv.zerotier.trim().is_empty() {
        "Direct / OS Routing".to_string()
    } else {
        let nid = app.zt_node_id.as_deref().unwrap_or("auto");
        format!("{} (Built-in libzt node: {nid})", srv.zerotier)
    };
    let tags = if srv.tags.is_empty() {
        "—".to_string()
    } else {
        srv.tags.join(", ")
    };

    let endpoint = format!("{}@{}:{}", srv.username, srv.host, srv.port);
    let tunnel_count = srv.saved_tunnels.len().to_string();
    let lines = vec![
        Line::from(""),
        kv_line("Name", &srv.name),
        kv_line("Endpoint", &endpoint),
        kv_line(
            "OS",
            srv.os.as_deref().unwrap_or("Auto-detected on connect"),
        ),
        kv_line("Auth Mode", auth_label),
        kv_line("ZeroTier", &zt),
        kv_line("Tags", &tags),
        kv_line(
            "Startup Cmd",
            if srv.startup_command.is_empty() {
                "—"
            } else {
                &srv.startup_command
            },
        ),
        kv_line("Saved Tunnels", &tunnel_count),
        Line::from(""),
        Line::from(Span::styled(
            "  Actions: [Enter] Open SSH   [s] Telemetry   [d] Docker   [g] Open Desktop GUI",
            Style::default()
                .fg(BRAND_INDIGO)
                .add_modifier(Modifier::BOLD),
        )),
    ];

    let panel = Paragraph::new(lines).wrap(Wrap { trim: false }).block(
        Block::default()
            .title(format!(" Details — {} ", srv.name))
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(BRAND_INDIGO))
            .style(Style::default().bg(BG_PANEL)),
    );
    f.render_widget(panel, area);
}

fn kv_line<'a>(k: &'a str, v: &'a str) -> Line<'a> {
    Line::from(vec![
        Span::styled(format!("  {k:<15} "), Style::default().fg(TEXT_MUTED)),
        Span::styled(v.to_string(), Style::default().fg(TEXT_PRIMARY)),
    ])
}

fn draw_stats_pane(f: &mut Frame, area: Rect, srv: &ServerSummary, app: &AppState) {
    let block = Block::default()
        .title(format!(
            " Telemetry — {} ([i] Details, [R] Refresh) ",
            srv.name
        ))
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(BRAND_INDIGO))
        .style(Style::default().bg(BG_PANEL));
    let inner = block.inner(area);
    f.render_widget(block, area);

    if app.stats_unsupported {
        let p = Paragraph::new(format!("\n  {STATS_UNSUPPORTED_MESSAGE}"))
            .style(Style::default().fg(AMBER))
            .wrap(Wrap { trim: false });
        f.render_widget(p, inner);
        return;
    }
    let Some(snap) = &app.last_stats else {
        let p = Paragraph::new("\n  Collecting live telemetry over SSH...")
            .style(Style::default().fg(TEXT_MUTED));
        f.render_widget(p, inner);
        return;
    };

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3),
            Constraint::Length(3),
            Constraint::Length(3),
            Constraint::Min(4),
        ])
        .split(inner);

    let cpu_pct = snap.cpu_pct.clamp(0.0, 100.0).round() as u16;
    let cpu_gauge = Gauge::default()
        .block(
            Block::default()
                .title(format!("CPU ({} cores)", snap.cores.len()))
                .borders(Borders::ALL)
                .border_style(Style::default().fg(BORDER_DIM)),
        )
        .gauge_style(Style::default().fg(BRAND_INDIGO).bg(BG_DARK))
        .percent(cpu_pct)
        .label(format!("{:.1}%", snap.cpu_pct));
    f.render_widget(cpu_gauge, chunks[0]);

    let mem_pct = snap.mem_pct.clamp(0.0, 100.0).round() as u16;
    let mem_gauge = Gauge::default()
        .block(
            Block::default()
                .title("Memory")
                .borders(Borders::ALL)
                .border_style(Style::default().fg(BORDER_DIM)),
        )
        .gauge_style(Style::default().fg(GREEN).bg(BG_DARK))
        .percent(mem_pct)
        .label(format!(
            "{:.0}/{:.0} MB ({:.1}%)",
            snap.mem.used_mb, snap.mem.total_mb, snap.mem_pct
        ));
    f.render_widget(mem_gauge, chunks[1]);

    let disk_pct = snap.disk_pct.clamp(0.0, 100.0).round() as u16;
    let disk_gauge = Gauge::default()
        .block(
            Block::default()
                .title("Root / Disk Usage")
                .borders(Borders::ALL)
                .border_style(Style::default().fg(BORDER_DIM)),
        )
        .gauge_style(Style::default().fg(AMBER).bg(BG_DARK))
        .percent(disk_pct)
        .label(format!("{:.1}%", snap.disk_pct));
    f.render_widget(disk_gauge, chunks[2]);

    let mut info_lines = vec![
        Line::from(format!(
            "  Uptime: {}   |   Load: {}",
            snap.uptime,
            snap.load_avg
                .as_ref()
                .map(|l| l.join(", "))
                .unwrap_or_else(|| "—".to_string())
        )),
        Line::from(format!(
            "  Network: Rx {:.1} KB/s   Tx {:.1} KB/s",
            snap.total_rx_bps / 1024.0,
            snap.total_tx_bps / 1024.0
        )),
    ];
    for g in &snap.gpus {
        info_lines.push(Line::from(format!(
            "  GPU [{}] {}: {:.0}% | {:.0}C | {:.0}/{:.0} MB",
            g.index, g.name, g.util_pct, g.temp_c, g.mem_used_mb, g.mem_total_mb
        )));
    }
    let info = Paragraph::new(info_lines)
        .style(Style::default().fg(TEXT_PRIMARY))
        .wrap(Wrap { trim: false });
    f.render_widget(info, chunks[3]);
}

fn draw_containers_pane(f: &mut Frame, area: Rect, srv: &ServerSummary, app: &mut AppState) {
    if let Some((cname, logs)) = &app.container_logs {
        // Borders take one cell on each side.
        let width = usize::from(area.width.saturating_sub(2)).max(1);
        let height = usize::from(area.height.saturating_sub(2)).max(1);
        let wrapped = wrap_log_lines(logs, width);
        let (start, end) = log_window(wrapped.len(), height, app.log_scroll);
        let position = if end == wrapped.len() {
            "end".to_string()
        } else {
            format!("{} more below", wrapped.len() - end)
        };
        let p = Paragraph::new(wrapped[start..end].join("\n"))
            .style(Style::default().fg(TEXT_PRIMARY))
            .block(
                Block::default()
                    .title(format!(
                        " Container Logs: {cname} — last {CONTAINER_LOG_TAIL} lines, {position} (Esc to close) "
                    ))
                    .borders(Borders::ALL)
                    .border_type(BorderType::Rounded)
                    .border_style(Style::default().fg(BRAND_INDIGO))
                    .style(Style::default().bg(BG_PANEL)),
            );
        // Keep the stored offset inside the text so scrolling back down responds at once.
        app.log_scroll = app.log_scroll.min(wrapped.len().saturating_sub(height));
        f.render_widget(p, area);
        return;
    }

    let rows: Vec<Row> = app
        .containers
        .iter()
        .map(|c| {
            let color = if c.state.eq_ignore_ascii_case("running") {
                GREEN
            } else {
                RED
            };
            Row::new(vec![
                c.name.clone(),
                c.image.clone(),
                c.state.clone(),
                c.status.clone(),
            ])
            .style(Style::default().fg(color))
        })
        .collect();

    let table = Table::new(
        rows,
        [
            Constraint::Percentage(26),
            Constraint::Percentage(34),
            Constraint::Percentage(14),
            Constraint::Percentage(26),
        ],
    )
    .header(
        Row::new(vec!["NAME", "IMAGE", "STATE", "STATUS"])
            .style(Style::default().fg(TEXT_MUTED).add_modifier(Modifier::BOLD)),
    )
    .block(
        Block::default()
            .title(format!(
                " Containers — {} ([n/p] Select, [t] Start, [x] Stop, [r] Restart (y confirms), [l] Logs) ",
                srv.name
            ))
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(BRAND_INDIGO))
            .style(Style::default().bg(BG_PANEL)),
    )
    .row_highlight_style(Style::default().bg(Color::Rgb(46, 52, 86)).fg(Color::White));

    f.render_stateful_widget(table, area, &mut app.container_state);
}

/// Breaks log text into display lines no wider than `width` characters.
fn wrap_log_lines(logs: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    let mut out = Vec::new();
    for line in logs.lines() {
        if line.is_empty() {
            out.push(String::new());
            continue;
        }
        let chars: Vec<char> = line.chars().collect();
        for chunk in chars.chunks(width) {
            out.push(chunk.iter().collect());
        }
    }
    out
}

/// The range of display lines to show: the last `height` lines, moved up by `scroll`.
fn log_window(total: usize, height: usize, scroll: usize) -> (usize, usize) {
    let max_scroll = total.saturating_sub(height);
    let end = total - scroll.min(max_scroll);
    (end.saturating_sub(height), end)
}

fn draw_footer(f: &mut Frame, area: Rect, app: &AppState) {
    let text = Line::from(vec![
        Span::styled(
            " Enter:SSH  /:Search  s:Stats  d:Docker  g:Desktop GUI  u:Update  q:Quit ",
            Style::default()
                .fg(TEXT_PRIMARY)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(" | ", Style::default().fg(BORDER_DIM)),
        Span::styled(
            &app.status_msg,
            if app.pending_action.is_some() {
                Style::default().fg(AMBER).add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(TEXT_MUTED)
            },
        ),
    ]);
    let p = Paragraph::new(text).style(Style::default().bg(BG_PANEL));
    f.render_widget(p, area);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn app_with_container() -> AppState {
        let mut app = AppState::new(Vec::new());
        app.pane = RightPane::Containers;
        app.containers = vec![ContainerSummary {
            id: "abc123".into(),
            image: "nginx".into(),
            name: "web".into(),
            status: "Up 2 hours".into(),
            state: "running".into(),
        }];
        app.container_state.select(Some(0));
        app
    }

    #[test]
    fn stop_and_restart_wait_for_confirmation() {
        let (tx, mut rx) = mpsc::unbounded_channel::<BgMsg>();
        for (code, action) in [
            (KeyCode::Char('x'), ContainerAction::Stop),
            (KeyCode::Char('r'), ContainerAction::Restart),
        ] {
            let mut app = app_with_container();
            assert!(matches!(
                handle_key(&mut app, key(code), &tx),
                KeyOutcome::Continue
            ));
            let pending = app.pending_action.clone().expect("the action must wait");
            assert_eq!(pending.action, action);
            assert_eq!(pending.container_id, "abc123");
            assert!(app.status_msg.contains("Press y to confirm"));
            assert!(
                rx.try_recv().is_err(),
                "nothing may run before confirmation"
            );
        }
    }

    #[test]
    fn any_other_key_cancels_and_is_swallowed() {
        let (tx, _rx) = mpsc::unbounded_channel::<BgMsg>();
        // `q` would normally quit and `x` would arm again: while a confirmation is
        // pending they only cancel it.
        for code in [
            KeyCode::Char('q'),
            KeyCode::Char('x'),
            KeyCode::Enter,
            KeyCode::Esc,
        ] {
            let mut app = app_with_container();
            handle_key(&mut app, key(KeyCode::Char('x')), &tx);
            assert!(app.pending_action.is_some());
            assert!(matches!(
                handle_key(&mut app, key(code), &tx),
                KeyOutcome::Continue
            ));
            assert!(app.pending_action.is_none());
            assert!(app.status_msg.starts_with("Cancelled"));
            assert_eq!(app.pane, RightPane::Containers);
        }
    }

    #[test]
    fn confirming_consumes_the_pending_action() {
        let (tx, _rx) = mpsc::unbounded_channel::<BgMsg>();
        let mut app = app_with_container();
        handle_key(&mut app, key(KeyCode::Char('r')), &tx);
        // No session in this test, so confirming reports that instead of running.
        handle_key(&mut app, key(KeyCode::Char('y')), &tx);
        assert!(app.pending_action.is_none());
        assert!(app.status_msg.contains("Not connected"));
        // A second `y` is an ordinary key again, not a repeat of the action.
        handle_key(&mut app, key(KeyCode::Char('y')), &tx);
        assert!(app.pending_action.is_none());
    }

    #[test]
    fn start_needs_no_confirmation_and_selection_change_drops_a_pending_one() {
        let (tx, _rx) = mpsc::unbounded_channel::<BgMsg>();
        let mut app = app_with_container();
        handle_key(&mut app, key(KeyCode::Char('t')), &tx);
        assert!(app.pending_action.is_none());

        handle_key(&mut app, key(KeyCode::Char('x')), &tx);
        assert!(app.pending_action.is_some());
        app.on_server_selection_changed();
        assert!(app.pending_action.is_none());
    }

    #[test]
    fn stop_without_a_selected_container_does_nothing() {
        let (tx, _rx) = mpsc::unbounded_channel::<BgMsg>();
        let mut app = AppState::new(Vec::new());
        app.pane = RightPane::Containers;
        handle_key(&mut app, key(KeyCode::Char('x')), &tx);
        assert!(app.pending_action.is_none());
    }

    #[test]
    fn log_view_scrolls_from_the_end() {
        assert_eq!(log_window(100, 10, 0), (90, 100));
        assert_eq!(log_window(100, 10, 5), (85, 95));
        // Scrolling past the top stops at the first line.
        assert_eq!(log_window(100, 10, 1000), (0, 10));
        // Fewer lines than the view: everything is shown.
        assert_eq!(log_window(3, 10, 7), (0, 3));
        assert_eq!(log_window(0, 10, 0), (0, 0));

        assert_eq!(
            wrap_log_lines("abcdefg\n\nxy", 3),
            vec!["abc", "def", "g", "", "xy"]
        );
        assert_eq!(wrap_log_lines("ab", 0), vec!["a", "b"]);
    }

    #[test]
    fn log_keys_scroll_instead_of_changing_the_server() {
        let (tx, _rx) = mpsc::unbounded_channel::<BgMsg>();
        let mut app = app_with_container();
        let logs: String = (0..50).map(|i| format!("line {i}\n")).collect();
        app.container_logs = Some(("web".into(), logs));

        handle_key(&mut app, key(KeyCode::Up), &tx);
        assert_eq!(app.log_scroll, 1);
        handle_key(&mut app, key(KeyCode::PageUp), &tx);
        assert_eq!(app.log_scroll, 21);
        handle_key(&mut app, key(KeyCode::Home), &tx);
        assert_eq!(app.log_scroll, 50);
        handle_key(&mut app, key(KeyCode::End), &tx);
        assert_eq!(app.log_scroll, 0);
        handle_key(&mut app, key(KeyCode::Down), &tx);
        assert_eq!(app.log_scroll, 0);
        assert!(app.container_logs.is_some());

        handle_key(&mut app, key(KeyCode::Esc), &tx);
        assert!(app.container_logs.is_none());
    }

    #[test]
    fn unsupported_statistics_are_reported_not_drawn_as_zeros() {
        let (tx, _rx) = mpsc::unbounded_channel::<BgMsg>();
        let mut app = AppState::new(Vec::new());
        app.active_server_id = Some("srv".into());
        app.stats_inflight = true;
        handle_bg_msg(
            &mut app,
            BgMsg::StatsUpdated {
                server_id: "srv".into(),
                raw: String::new(),
            },
            &tx,
        );
        assert!(app.stats_unsupported);
        assert!(app.last_stats.is_none());
        assert!(!app.stats_inflight);
    }
}
