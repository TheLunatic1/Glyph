use crate::vault_ops::{open_unlocked_vault, parse_adhoc_target, resolve_server};
use anyhow::{anyhow, bail, Context, Result};
use crossterm::event::{
    self, DisableBracketedPaste, EnableBracketedPaste, Event, KeyCode, KeyEvent, KeyEventKind,
    KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use crossterm::execute;
use crossterm::terminal::{disable_raw_mode, enable_raw_mode, size};
use glyph_core::containers::ContainerAction;
use glyph_core::models::{AuthMethod, ConnectionConfig};
use glyph_core::sftp::format_permissions_octal;
use glyph_core::ssh::{
    AuthPrompt, ConnectPrompts, ExecError, ExecOptions, ExecOutput, HostKeyPrompt, SessionEvent,
    ShellEvent, SshSession, TrustedHostRecord,
};
use glyph_core::telemetry::{telemetry_unsupported, TelemetryTracker};
use glyph_core::vault::VaultManager;
use std::collections::HashMap;
use std::io::{self, IsTerminal, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

pub struct RawModeGuard {
    active: bool,
}

impl RawModeGuard {
    pub fn enter() -> Result<Self> {
        enable_raw_mode().context("Failed to enable terminal raw mode")?;
        let _ = execute!(io::stdout(), EnableBracketedPaste);
        Ok(Self { active: true })
    }
}

impl Drop for RawModeGuard {
    fn drop(&mut self) {
        if self.active {
            let _ = execute!(io::stdout(), DisableBracketedPaste);
            let _ = disable_raw_mode();
            self.active = false;
        }
    }
}

/// Terminal modes the remote program has switched on, tracked from its output so that
/// local key, paste and mouse events are encoded the way it asked for.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RemoteModes {
    /// DECCKM (`CSI ? 1 h`): arrow keys are sent as `ESC O x`.
    pub app_cursor: bool,
    /// `CSI ? 2004 h`: pasted text must be wrapped in `ESC[200~ ... ESC[201~`.
    pub bracketed_paste: bool,
    /// `CSI ? 1000 h`: report button presses and releases.
    pub mouse_click: bool,
    /// `CSI ? 1002 h`: also report motion while a button is held.
    pub mouse_drag: bool,
    /// `CSI ? 1003 h`: report all motion.
    pub mouse_motion: bool,
    /// `CSI ? 1006 h`: SGR coordinate format.
    pub mouse_sgr: bool,
}

impl RemoteModes {
    pub fn mouse_enabled(&self) -> bool {
        self.mouse_click || self.mouse_drag || self.mouse_motion
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum ScanState {
    #[default]
    Ground,
    Escape,
    /// Inside `CSI`; `true` once the private marker `?` was seen.
    Csi(bool),
    /// Inside a CSI sequence this tracker does not care about.
    CsiIgnore,
}

/// Follows `CSI ? Pm h` / `CSI ? Pm l` in the remote output. It keeps its place across
/// chunks, so a sequence split between two network packets is still seen.
#[derive(Debug, Default)]
pub(crate) struct RemoteModeTracker {
    modes: RemoteModes,
    state: ScanState,
    params: Vec<u16>,
    current: Option<u16>,
}

impl RemoteModeTracker {
    pub fn modes(&self) -> RemoteModes {
        self.modes
    }

    pub fn feed(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.state = match (self.state, b) {
                (_, 0x1b) => ScanState::Escape,
                (ScanState::Escape, b'[') => {
                    self.params.clear();
                    self.current = None;
                    ScanState::Csi(false)
                }
                (ScanState::Escape, _) => ScanState::Ground,
                (ScanState::Csi(false), b'?')
                    if self.params.is_empty() && self.current.is_none() =>
                {
                    ScanState::Csi(true)
                }
                (ScanState::Csi(private), b'0'..=b'9') => {
                    let digit = u16::from(b - b'0');
                    self.current = Some(
                        self.current
                            .unwrap_or(0)
                            .saturating_mul(10)
                            .saturating_add(digit),
                    );
                    ScanState::Csi(private)
                }
                (ScanState::Csi(private), b';') => {
                    self.push_param();
                    ScanState::Csi(private)
                }
                (ScanState::Csi(true), b'h' | b'l') => {
                    self.push_param();
                    let on = b == b'h';
                    for i in 0..self.params.len() {
                        self.apply(self.params[i], on);
                    }
                    ScanState::Ground
                }
                // Any other final byte ends the sequence; intermediates make it one we skip.
                (ScanState::Csi(_) | ScanState::CsiIgnore, 0x40..=0x7e) => ScanState::Ground,
                (ScanState::Csi(_) | ScanState::CsiIgnore, _) => ScanState::CsiIgnore,
                (ScanState::Ground, _) => ScanState::Ground,
            };
        }
    }

    fn push_param(&mut self) {
        // A hostile stream cannot grow this without bound.
        if self.params.len() < 32 {
            self.params.push(self.current.unwrap_or(0));
        }
        self.current = None;
    }

    fn apply(&mut self, mode: u16, on: bool) {
        match mode {
            1 => self.modes.app_cursor = on,
            1000 => self.modes.mouse_click = on,
            1002 => self.modes.mouse_drag = on,
            1003 => self.modes.mouse_motion = on,
            1006 => self.modes.mouse_sgr = on,
            2004 => self.modes.bracketed_paste = on,
            _ => {}
        }
    }
}

/// Bytes to send for text pasted into the local terminal. Line breaks become carriage
/// returns, as typed input would. If the remote program asked for bracketed paste the text
/// is wrapped in the markers it expects, with escape and Ctrl+C characters removed so the
/// pasted text cannot end the bracket itself.
pub(crate) fn paste_to_bytes(text: &str, bracketed: bool) -> Vec<u8> {
    let normalized = text.replace("\r\n", "\r").replace('\n', "\r");
    if !bracketed {
        return normalized.into_bytes();
    }
    let filtered: String = normalized
        .chars()
        .filter(|c| !matches!(c, '\x1b' | '\x03'))
        .collect();
    let mut out = Vec::with_capacity(filtered.len() + 12);
    out.extend_from_slice(b"\x1b[200~");
    out.extend_from_slice(filtered.as_bytes());
    out.extend_from_slice(b"\x1b[201~");
    out
}

/// xterm modifier parameter: 1 + Shift(1) + Alt(2) + Ctrl(4). `None` without modifiers.
fn xterm_modifier_param(mods: KeyModifiers) -> Option<u8> {
    let code = 1
        + u8::from(mods.contains(KeyModifiers::SHIFT))
        + 2 * u8::from(mods.contains(KeyModifiers::ALT))
        + 4 * u8::from(mods.contains(KeyModifiers::CONTROL));
    (code > 1).then_some(code)
}

/// `CSI 1 ; mod X` style keys (arrows, Home, End, F1-F4).
fn csi_letter_key(letter: char, mods: KeyModifiers, ss3_when_plain: bool) -> Vec<u8> {
    match xterm_modifier_param(mods) {
        Some(m) => format!("\x1b[1;{m}{letter}").into_bytes(),
        None if ss3_when_plain => format!("\x1bO{letter}").into_bytes(),
        None => format!("\x1b[{letter}").into_bytes(),
    }
}

/// `CSI n ; mod ~` style keys (Insert, Delete, PageUp, PageDown, F5-F12).
fn csi_tilde_key(number: u8, mods: KeyModifiers) -> Vec<u8> {
    match xterm_modifier_param(mods) {
        Some(m) => format!("\x1b[{number};{m}~").into_bytes(),
        None => format!("\x1b[{number}~").into_bytes(),
    }
}

/// Encodes a local mouse event as the report the remote program asked for, or `None` if
/// it did not ask for this kind of event.
pub(crate) fn mouse_event_to_bytes(ev: MouseEvent, modes: RemoteModes) -> Option<Vec<u8>> {
    if !modes.mouse_enabled() {
        return None;
    }
    let button_code = |b: MouseButton| match b {
        MouseButton::Left => 0u32,
        MouseButton::Middle => 1,
        MouseButton::Right => 2,
    };
    let (mut code, release) = match ev.kind {
        MouseEventKind::Down(b) => (button_code(b), false),
        MouseEventKind::Up(b) => (button_code(b), true),
        MouseEventKind::Drag(b) if modes.mouse_drag || modes.mouse_motion => {
            (button_code(b) + 32, false)
        }
        MouseEventKind::Moved if modes.mouse_motion => (3 + 32, false),
        MouseEventKind::ScrollUp => (64, false),
        MouseEventKind::ScrollDown => (65, false),
        MouseEventKind::ScrollLeft => (66, false),
        MouseEventKind::ScrollRight => (67, false),
        _ => return None,
    };
    if ev.modifiers.contains(KeyModifiers::SHIFT) {
        code += 4;
    }
    if ev.modifiers.contains(KeyModifiers::ALT) {
        code += 8;
    }
    if ev.modifiers.contains(KeyModifiers::CONTROL) {
        code += 16;
    }
    let (col, row) = (u32::from(ev.column) + 1, u32::from(ev.row) + 1);
    if modes.mouse_sgr {
        let suffix = if release { 'm' } else { 'M' };
        return Some(format!("\x1b[<{code};{col};{row}{suffix}").into_bytes());
    }
    // Legacy format: one byte per value, and a release does not say which button.
    if release {
        code = (code & !0b11) | 3;
    }
    let (b, x, y) = (32 + code, 32 + col, 32 + row);
    if b > 255 || x > 255 || y > 255 {
        return None;
    }
    Some(vec![0x1b, b'[', b'M', b as u8, x as u8, y as u8])
}

/// Encodes a `crossterm` keyboard event into ANSI/VT bytes suitable for a remote PTY.
/// `app_cursor` is the remote program's cursor-key mode (see [`RemoteModes`]).
pub(crate) fn key_event_to_bytes(ev: KeyEvent, app_cursor: bool) -> Option<Vec<u8>> {
    if ev.kind == KeyEventKind::Release {
        return None;
    }
    let ctrl = ev.modifiers.contains(KeyModifiers::CONTROL);
    let alt = ev.modifiers.contains(KeyModifiers::ALT);
    let mods = ev.modifiers;

    let mut out = match ev.code {
        KeyCode::Char(c) => {
            if ctrl {
                let lower = c.to_ascii_lowercase();
                if lower.is_ascii_lowercase() {
                    vec![(lower as u8) - b'a' + 1]
                } else {
                    match c {
                        ' ' | '2' | '@' => vec![0x00],
                        '[' | '3' => vec![0x1b],
                        '\\' | '4' => vec![0x1c],
                        ']' | '5' => vec![0x1d],
                        '^' | '6' => vec![0x1e],
                        '_' | '7' | '/' => vec![0x1f],
                        '8' | '?' => vec![0x7f],
                        _ => {
                            let mut buf = [0u8; 4];
                            c.encode_utf8(&mut buf).as_bytes().to_vec()
                        }
                    }
                }
            } else {
                let mut buf = [0u8; 4];
                c.encode_utf8(&mut buf).as_bytes().to_vec()
            }
        }
        KeyCode::Enter => vec![b'\r'],
        KeyCode::Backspace => vec![0x7f],
        KeyCode::Tab => vec![b'\t'],
        KeyCode::BackTab => b"\x1b[Z".to_vec(),
        KeyCode::Esc => vec![0x1b],
        // Modified cursor and function keys carry the xterm modifier parameter, which is
        // what makes Ctrl+Left / Alt+Right word movement and Shift+F-keys work remotely.
        KeyCode::Up => csi_letter_key('A', mods, app_cursor),
        KeyCode::Down => csi_letter_key('B', mods, app_cursor),
        KeyCode::Right => csi_letter_key('C', mods, app_cursor),
        KeyCode::Left => csi_letter_key('D', mods, app_cursor),
        KeyCode::Home => csi_letter_key('H', mods, app_cursor),
        KeyCode::End => csi_letter_key('F', mods, app_cursor),
        KeyCode::PageUp => csi_tilde_key(5, mods),
        KeyCode::PageDown => csi_tilde_key(6, mods),
        KeyCode::Insert => csi_tilde_key(2, mods),
        KeyCode::Delete => csi_tilde_key(3, mods),
        KeyCode::F(1) => csi_letter_key('P', mods, true),
        KeyCode::F(2) => csi_letter_key('Q', mods, true),
        KeyCode::F(3) => csi_letter_key('R', mods, true),
        KeyCode::F(4) => csi_letter_key('S', mods, true),
        KeyCode::F(5) => csi_tilde_key(15, mods),
        KeyCode::F(6) => csi_tilde_key(17, mods),
        KeyCode::F(7) => csi_tilde_key(18, mods),
        KeyCode::F(8) => csi_tilde_key(19, mods),
        KeyCode::F(9) => csi_tilde_key(20, mods),
        KeyCode::F(10) => csi_tilde_key(21, mods),
        KeyCode::F(11) => csi_tilde_key(23, mods),
        KeyCode::F(12) => csi_tilde_key(24, mods),
        _ => return None,
    };

    if alt
        && matches!(
            ev.code,
            KeyCode::Char(_) | KeyCode::Backspace | KeyCode::Enter
        )
    {
        out.insert(0, 0x1b);
    }

    Some(out)
}

fn read_tty_yes_no(prompt_text: &str) -> bool {
    eprint!("{prompt_text} [y/N]: ");
    let _ = io::stderr().flush();
    if let Ok(mut tty) = open_prompt_reader() {
        let mut buf = String::new();
        let mut b = [0u8; 1];
        while tty.read(&mut b).unwrap_or(0) == 1 {
            if b[0] == b'\n' || b[0] == b'\r' {
                break;
            }
            buf.push(b[0] as char);
        }
        let ans = buf.trim().to_ascii_lowercase();
        ans == "y" || ans == "yes"
    } else {
        false
    }
}

fn open_prompt_reader() -> io::Result<Box<dyn Read + Send>> {
    #[cfg(unix)]
    if let Ok(f) = std::fs::File::open("/dev/tty") {
        return Ok(Box::new(f));
    }
    Ok(Box::new(io::stdin()))
}

pub struct CliConnection {
    pub session: SshSession,
    pub startup_command: String,
    pub display_name: String,
    pub os: Option<String>,
    pub event_rx: mpsc::UnboundedReceiver<SessionEvent>,
}

/// What to do when the server's host key is not the one on record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostKeyPolicy {
    /// Show the fingerprint and ask on the terminal. Refuses when stdin is not a terminal.
    Prompt,
    /// `--trust-host`: accept and save a never-seen key without asking. A changed key
    /// still needs confirmation on the terminal.
    TrustNew,
    /// Never use the terminal: refuse unknown and changed keys. For connections opened
    /// behind a full-screen UI, where a prompt could neither be seen nor answered.
    RefuseSilently,
}

impl HostKeyPolicy {
    pub fn from_trust_flag(trust_host: bool) -> Self {
        if trust_host {
            Self::TrustNew
        } else {
            Self::Prompt
        }
    }
}

/// Everything needed to open a connection, read from the vault up front so the vault does
/// not have to stay borrowed (or locked) while the network connection is being made.
pub struct ConnectPlan {
    cfg: ConnectionConfig,
    known_hosts: HashMap<String, String>,
    server_id: Option<String>,
    startup_command: String,
    display_name: String,
}

/// Results of a connection attempt that belong in the vault: host keys the user accepted
/// and the detected operating system.
pub struct ConnectRecord {
    server_id: Option<String>,
    os: Option<String>,
    newly_trusted_hosts: Vec<TrustedHostRecord>,
}

impl ConnectRecord {
    /// Saves accepted host keys and the detected OS. Returns a description of anything
    /// that could not be saved.
    pub fn save(&self, vault: &mut VaultManager) -> Vec<String> {
        let mut problems = Vec::new();
        for rec in &self.newly_trusted_hosts {
            if let Err(e) =
                vault.trust_host_key(&rec.host, rec.port, &rec.algorithm, &rec.fingerprint_sha256)
            {
                problems.push(format!(
                    "could not save the host key of {}:{}: {e:#}",
                    rec.host, rec.port
                ));
            }
        }
        if let (Some(sid), Some(os)) = (&self.server_id, &self.os) {
            if let Err(e) = vault.update_server_os(sid, Some(os.clone())) {
                problems.push(format!("could not save the detected OS: {e:#}"));
            }
        }
        problems
    }
}

pub async fn connect_target(
    vault: &mut VaultManager,
    target: &str,
    policy: HostKeyPolicy,
    zerotier_override: Option<String>,
    key_override: Option<String>,
    port_override: Option<u16>,
    show_status: bool,
) -> Result<CliConnection> {
    let plan = plan_connection(
        vault,
        target,
        zerotier_override,
        key_override,
        port_override,
    )?;
    let (conn, record) = establish_connection(plan, policy, show_status).await?;
    for problem in record.save(vault) {
        eprintln!("Warning: {problem}");
    }
    Ok(conn)
}

pub fn plan_connection(
    vault: &VaultManager,
    target: &str,
    zerotier_override: Option<String>,
    key_override: Option<String>,
    port_override: Option<u16>,
) -> Result<ConnectPlan> {
    // Effective port and username, so the display name never shows `:0` or a blank user.
    let servers = vault.list_servers_effective();
    let mut server_id: Option<String> = None;
    let mut startup_command = String::new();
    let display_name: String;

    let mut cfg = if let Some((user, host, port)) = parse_adhoc_target(target) {
        display_name = format!("{user}@{host}:{port}");
        let mut password = None;
        if key_override.as_ref().is_none_or(|k| k.trim().is_empty())
            && std::env::var_os("SSH_AUTH_SOCK").is_none()
            && io::stdin().is_terminal()
        {
            let pw = rpassword::prompt_password(format!(
                "SSH password for {user}@{host} (leave blank for key/agent): "
            ))
            .unwrap_or_default();
            if !pw.is_empty() {
                password = Some(pw);
            }
        }
        ConnectionConfig {
            host,
            port,
            username: user,
            password,
            private_key_path: key_override.clone(),
            auth_method: if key_override.is_some() {
                AuthMethod::KeyFile
            } else {
                AuthMethod::Password
            },
            ..Default::default()
        }
    } else {
        let srv = resolve_server(&servers, target)?.clone();
        server_id = Some(srv.id.clone());
        startup_command = srv.startup_command.clone();
        display_name = if srv.name.is_empty() {
            format!("{}@{}:{}", srv.username, srv.host, srv.port)
        } else {
            format!("{} ({}@{}:{})", srv.name, srv.username, srv.host, srv.port)
        };
        vault.get_connection_config(&srv.id)?
    };

    if let Some(zt) = zerotier_override {
        if !zt.trim().is_empty() {
            cfg.zerotier = zt.trim().to_string();
        }
    }
    if let Some(key) = key_override {
        if !key.trim().is_empty() {
            cfg.private_key_path = Some(key);
            // Asked for on the command line: use it first and report a problem with it.
            cfg.auth_method = AuthMethod::KeyFile;
        }
    }
    if let Some(p) = port_override {
        if p > 0 {
            cfg.port = p;
        }
    }

    Ok(ConnectPlan {
        cfg,
        known_hosts: vault.known_hosts_map(),
        server_id,
        startup_command,
        display_name,
    })
}

/// Decides a host-key question without the terminal, or says that the user must be asked.
/// `None` means "ask".
fn host_key_decision_without_user(
    policy: HostKeyPolicy,
    key_changed: bool,
    stdin_is_terminal: bool,
) -> Option<bool> {
    match (policy, key_changed) {
        (HostKeyPolicy::RefuseSilently, _) => Some(false),
        (HostKeyPolicy::TrustNew, false) => Some(true),
        _ if !stdin_is_terminal => Some(false),
        _ => None,
    }
}

/// Explanation shown when a background connection was refused because of its host key.
fn silent_refusal_message(prompt: &HostKeyPrompt) -> String {
    match &prompt.mismatch_expected {
        Some(expected) => format!(
            "The host key of {}:{} has CHANGED (expected {expected}, received {} {}). \
             Nothing was sent. If the change is expected, press Enter on the server to open \
             an SSH session and confirm the new key there.",
            prompt.host, prompt.port, prompt.algorithm, prompt.fingerprint_sha256
        ),
        None => format!(
            "The host key of {}:{} is not trusted yet ({} {}). Press Enter on the server to \
             open an SSH session once and confirm the fingerprint; no credentials were sent.",
            prompt.host, prompt.port, prompt.algorithm, prompt.fingerprint_sha256
        ),
    }
}

fn answer_host_key_prompt(policy: HostKeyPolicy, prompt: &HostKeyPrompt) -> bool {
    let key_changed = prompt.mismatch_expected.is_some();
    let stdin_is_terminal = io::stdin().is_terminal();
    let decided = host_key_decision_without_user(policy, key_changed, stdin_is_terminal);
    if policy == HostKeyPolicy::RefuseSilently {
        // Nothing may be written to the terminal: a full-screen UI owns it.
        return false;
    }

    if let Some(expected) = &prompt.mismatch_expected {
        eprintln!(
            "\nWARNING: HOST KEY MISMATCH FOR {}:{}!",
            prompt.host, prompt.port
        );
        eprintln!("  Algorithm: {alg}", alg = prompt.algorithm);
        eprintln!("  Expected:  {expected}");
        eprintln!("  Received:  {}", prompt.fingerprint_sha256);
        return match decided {
            Some(answer) => answer,
            None => read_tty_yes_no("Continue despite possible MITM attack?"),
        };
    }

    match decided {
        Some(true) => {
            eprintln!(
                "Trusting {} ({}) fingerprint {}",
                prompt.host, prompt.algorithm, prompt.fingerprint_sha256
            );
            true
        }
        Some(false) => {
            eprintln!(
                "Refusing unknown host {}:{} in non-interactive mode (re-run with --trust-host to accept {}).",
                prompt.host, prompt.port, prompt.fingerprint_sha256
            );
            false
        }
        None => {
            eprintln!(
                "\nUnknown SSH host {}:{} ({})",
                prompt.host, prompt.port, prompt.algorithm
            );
            eprintln!("  SHA256: {}", prompt.fingerprint_sha256);
            read_tty_yes_no("Trust and save this host key?")
        }
    }
}

/// Asks the questions of a keyboard-interactive login (one-time codes and the like) on
/// the terminal. `None` cancels the login.
fn answer_auth_prompt(prompt: &AuthPrompt) -> Option<Vec<String>> {
    if !prompt.name.trim().is_empty() {
        eprintln!("\n{}", prompt.name.trim());
    }
    if !prompt.instructions.trim().is_empty() {
        eprintln!("{}", prompt.instructions.trim());
    }
    let mut answers = Vec::with_capacity(prompt.prompts.len());
    for item in &prompt.prompts {
        let label = if item.prompt.trim().is_empty() {
            format!("{}@{}: ", prompt.username, prompt.host)
        } else {
            item.prompt.clone()
        };
        let answer = if item.echo {
            eprint!("{label}");
            let _ = io::stderr().flush();
            let mut line = String::new();
            io::stdin().read_line(&mut line).ok()?;
            line.trim_end_matches(['\r', '\n']).to_string()
        } else {
            rpassword::prompt_password(&label).ok()?
        };
        answers.push(answer);
    }
    Some(answers)
}

/// Opens the connection described by `plan`. Nothing is written to the vault here; the
/// caller saves the returned [`ConnectRecord`].
pub async fn establish_connection(
    plan: ConnectPlan,
    policy: HostKeyPolicy,
    show_status: bool,
) -> Result<(CliConnection, ConnectRecord)> {
    let ConnectPlan {
        cfg,
        known_hosts,
        server_id,
        startup_command,
        display_name,
    } = plan;

    let (event_tx, mut event_rx) = mpsc::unbounded_channel();
    let (host_key_tx, mut host_key_rx) = mpsc::unbounded_channel::<HostKeyPrompt>();
    let refusal: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));

    let refusal_slot = Arc::clone(&refusal);
    tokio::spawn(async move {
        while let Some(prompt) = host_key_rx.recv().await {
            let accept = answer_host_key_prompt(policy, &prompt);
            if !accept && policy == HostKeyPolicy::RefuseSilently {
                if let Ok(mut slot) = refusal_slot.lock() {
                    *slot = Some(silent_refusal_message(&prompt));
                }
            }
            let _ = prompt.responder.send(accept);
        }
    });

    // One-time codes can only be asked for when a person is at the terminal.
    let auth_prompt_tx = if policy != HostKeyPolicy::RefuseSilently && io::stdin().is_terminal() {
        let (tx, mut rx) = mpsc::unbounded_channel::<AuthPrompt>();
        tokio::spawn(async move {
            while let Some(prompt) = rx.recv().await {
                let answers = answer_auth_prompt(&prompt);
                let _ = prompt.responder.send(answers);
            }
        });
        Some(tx)
    } else {
        None
    };

    let connect_fut = SshSession::connect_with(
        cfg,
        known_hosts,
        event_tx,
        ConnectPrompts {
            host_key_tx,
            auth_prompt_tx,
        },
    );
    tokio::pin!(connect_fut);

    let result = loop {
        tokio::select! {
            res = &mut connect_fut => break res,
            ev = event_rx.recv() => {
                if let Some(SessionEvent::Status(msg)) = ev {
                    if show_status {
                        eprintln!("> {msg}");
                    }
                }
            }
        }
    };
    let outcome = match result {
        Ok(outcome) => outcome,
        Err(e) => {
            let refused = refusal.lock().ok().and_then(|mut slot| slot.take());
            return Err(match refused {
                Some(message) => anyhow!(message),
                None => e,
            });
        }
    };

    let record = ConnectRecord {
        server_id,
        os: outcome.os.clone(),
        newly_trusted_hosts: outcome.newly_trusted_hosts,
    };
    Ok((
        CliConnection {
            session: outcome.session,
            startup_command,
            display_name,
            os: outcome.os,
            event_rx,
        },
        record,
    ))
}

pub async fn run_interactive_shell(conn: CliConnection) -> Result<()> {
    let CliConnection {
        session,
        startup_command,
        mut event_rx,
        ..
    } = conn;

    let (tx_ev, mut rx_ev) = mpsc::unbounded_channel();
    let tx_forward = tx_ev.clone();
    tokio::spawn(async move {
        while let Some(ev) = event_rx.recv().await {
            let _ = tx_forward.send(ev);
        }
    });

    let (cols, rows) = size().unwrap_or((120, 36));
    let _raw_guard = RawModeGuard::enter()?;
    let shell = session
        .open_shell("cli-main".to_string(), cols as u32, rows as u32, tx_ev)
        .await?;

    let trimmed_startup = startup_command.trim();
    if !trimmed_startup.is_empty() {
        let mut bytes = trimmed_startup.as_bytes().to_vec();
        bytes.push(b'\r');
        shell.write(bytes);
    }

    let cancel = CancellationToken::new();
    let input_cancel = cancel.clone();
    let input_shell = shell.clone();
    // Modes the remote program switched on, shared with the input thread so keys, pastes
    // and mouse events are encoded the way that program asked for.
    let remote_modes = Arc::new(Mutex::new(RemoteModes::default()));
    let input_modes = Arc::clone(&remote_modes);

    let input_task = tokio::task::spawn_blocking(move || {
        let current_modes = || input_modes.lock().map(|m| *m).unwrap_or_default();
        while !input_cancel.is_cancelled() {
            match event::poll(Duration::from_millis(25)) {
                Ok(true) => match event::read() {
                    Ok(Event::Key(kev)) => {
                        if let Some(bytes) = key_event_to_bytes(kev, current_modes().app_cursor) {
                            input_shell.write(bytes);
                        }
                    }
                    Ok(Event::Paste(text)) => {
                        if !text.is_empty() {
                            input_shell
                                .write(paste_to_bytes(&text, current_modes().bracketed_paste));
                        }
                    }
                    Ok(Event::Mouse(mev)) => {
                        if let Some(bytes) = mouse_event_to_bytes(mev, current_modes()) {
                            input_shell.write(bytes);
                        }
                    }
                    Ok(Event::Resize(c, r)) => {
                        input_shell.resize(c as u32, r as u32);
                    }
                    Ok(_) => {}
                    Err(_) => break,
                },
                Ok(false) => {}
                Err(_) => break,
            }
        }
    });

    let mut stdout = io::stdout();
    let mut disconnect_reason: Option<String> = None;
    let mut mode_tracker = RemoteModeTracker::default();

    while let Some(ev) = rx_ev.recv().await {
        match ev {
            SessionEvent::Shell(ShellEvent::Data { bytes, .. }) => {
                mode_tracker.feed(&bytes);
                if let Ok(mut modes) = remote_modes.lock() {
                    *modes = mode_tracker.modes();
                }
                stdout.write_all(&bytes)?;
                stdout.flush()?;
            }
            SessionEvent::Shell(ShellEvent::Closed { .. }) => break,
            SessionEvent::Disconnected(reason) => {
                disconnect_reason = Some(reason);
                break;
            }
            SessionEvent::Stats(_)
            | SessionEvent::StatsUnavailable(_)
            | SessionEvent::Status(_) => {}
        }
    }

    cancel.cancel();
    shell.close();
    let _ = input_task.await;
    drop(_raw_guard);
    session.disconnect().await;

    // A session that ended because the connection dropped is a failure, like with ssh.
    if let Some(reason) = disconnect_reason {
        if !reason.is_empty() && !reason.contains("User disconnected") {
            bail!("Session closed: {reason}");
        }
    }
    Ok(())
}

/// Exit code used when the connection itself failed, as `ssh` does.
pub const EXIT_TRANSPORT_FAILURE: i32 = 255;

pub async fn cmd_connect(
    target: &str,
    trust_host: bool,
    zerotier: Option<String>,
    key: Option<String>,
    port: Option<u16>,
) -> Result<()> {
    let mut vault = open_unlocked_vault()?;
    let conn = connect_target(
        &mut vault,
        target,
        HostKeyPolicy::from_trust_flag(trust_host),
        zerotier,
        key,
        port,
        true,
    )
    .await?;
    run_interactive_shell(conn).await
}

/// Exit code for a finished remote command: its own exit status when the server reported
/// one, `128 + signal` when it was killed by a signal, and 255 when there is nothing to
/// report (channel closed without a status, or the output limit stopped the command).
/// A status above 255 (Windows servers report full 32-bit exit codes) becomes 1: a
/// process exit code keeps only its low 8 bits on Unix, so 256 would otherwise read as 0.
pub(crate) fn exec_exit_code(out: &ExecOutput) -> i32 {
    if out.truncated {
        return EXIT_TRANSPORT_FAILURE;
    }
    if let Some(code) = out.exit_status {
        return u8::try_from(code).map_or(1, i32::from);
    }
    let signal_number = match out.exit_signal.as_deref() {
        Some("HUP") => Some(1),
        Some("INT") => Some(2),
        Some("QUIT") => Some(3),
        Some("ILL") => Some(4),
        Some("ABRT") => Some(6),
        Some("FPE") => Some(8),
        Some("KILL") => Some(9),
        Some("SEGV") => Some(11),
        Some("PIPE") => Some(13),
        Some("ALRM") => Some(14),
        Some("TERM") => Some(15),
        _ => None,
    };
    signal_number.map_or(EXIT_TRANSPORT_FAILURE, |n| 128 + n)
}

fn write_exec_output(out: &ExecOutput) -> io::Result<()> {
    write_exec_output_to(out, &mut io::stdout().lock(), &mut io::stderr().lock())
}

/// Writes remote stdout and stderr to the matching local streams once the command has
/// finished (the output is collected in memory first, so a streaming command such as
/// `tail -f` shows nothing until it ends). No trailing newline is added. The output is
/// decoded as UTF-8 on the way: bytes that are not valid UTF-8 become U+FFFD, so `exec`
/// is not a byte-exact pipe for binary data.
///
/// A reader that has gone away (`| head`) is not an error: the rest of that stream is
/// dropped and the exit code is still the remote command's.
fn write_exec_output_to(
    out: &ExecOutput,
    stdout: &mut impl Write,
    stderr: &mut impl Write,
) -> io::Result<()> {
    fn write_stream(w: &mut impl Write, bytes: &[u8]) -> io::Result<()> {
        match w.write_all(bytes).and_then(|()| w.flush()) {
            Err(e) if e.kind() == io::ErrorKind::BrokenPipe => Ok(()),
            other => other,
        }
    }
    write_stream(stdout, out.stdout.as_bytes())?;
    write_stream(stderr, out.stderr.as_bytes())
}

/// Largest amount of output `exec` collects before stopping the remote command.
const CLI_EXEC_MAX_OUTPUT_BYTES: usize = 256 * 1024 * 1024;

/// Runs a remote command and returns the exit code `glyph-cli exec` should end with.
pub async fn cmd_exec(
    target: &str,
    command: &[String],
    trust_host: bool,
    zerotier: Option<String>,
    key: Option<String>,
    port: Option<u16>,
) -> Result<i32> {
    let cmd_str = command.join(" ");
    if cmd_str.trim().is_empty() {
        bail!("Command cannot be empty");
    }
    let mut vault = open_unlocked_vault()?;
    let conn = connect_target(
        &mut vault,
        target,
        HostKeyPolicy::from_trust_flag(trust_host),
        zerotier,
        key,
        port,
        true,
    )
    .await?;

    // No time limit: a script decides how long its command may run. Ctrl+C stops the
    // remote command instead.
    let cancel = CancellationToken::new();
    let on_ctrl_c = cancel.clone();
    let ctrl_c_task = tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            on_ctrl_c.cancel();
        }
    });
    let options = ExecOptions::default()
        .with_timeout(None)
        .with_max_output_bytes(CLI_EXEC_MAX_OUTPUT_BYTES)
        .with_cancel(cancel);
    let result = conn.session.exec_with(&cmd_str, options).await;
    ctrl_c_task.abort();
    conn.session.disconnect().await;

    match result {
        Ok(out) => {
            write_exec_output(&out)?;
            if out.truncated {
                eprintln!(
                    "glyph-cli: output limit of {} MiB reached; the remote command was stopped",
                    CLI_EXEC_MAX_OUTPUT_BYTES / (1024 * 1024)
                );
            } else if out.exit_status.is_none() {
                match &out.exit_signal {
                    Some(sig) => eprintln!("glyph-cli: remote command killed by signal {sig}"),
                    None => eprintln!("glyph-cli: the server reported no exit status"),
                }
            }
            Ok(exec_exit_code(&out))
        }
        Err(e) => match e.downcast::<ExecError>() {
            Ok(ExecError::Cancelled { partial }) => {
                write_exec_output(&partial)?;
                eprintln!("glyph-cli: interrupted");
                Ok(130)
            }
            Ok(ExecError::TimedOut { partial, timeout }) => {
                write_exec_output(&partial)?;
                eprintln!(
                    "glyph-cli: remote command timed out after {} s",
                    timeout.as_secs()
                );
                Ok(124)
            }
            Err(other) => Err(other),
        },
    }
}

/// Shown instead of a row of zeros when the server does not have the Linux tools the
/// statistics are read with.
pub const STATS_UNSUPPORTED_MESSAGE: &str =
    "This server does not provide the Linux tools Glyph reads statistics from \
     (top, free, df, /proc). Statistics are only available for Linux hosts.";

pub async fn cmd_stats(
    target: &str,
    watch: bool,
    trust_host: bool,
    zerotier: Option<String>,
) -> Result<()> {
    let mut vault = open_unlocked_vault()?;
    let conn = connect_target(
        &mut vault,
        target,
        HostKeyPolicy::from_trust_flag(trust_host),
        zerotier,
        None,
        None,
        true,
    )
    .await?;
    let mut tracker = TelemetryTracker::new();

    loop {
        let raw = conn.session.telemetry_raw().await?;
        if telemetry_unsupported(&raw) {
            conn.session.disconnect().await;
            bail!("{STATS_UNSUPPORTED_MESSAGE}");
        }
        let snap = tracker.parse(&raw);
        if watch {
            print!("\x1b[2J\x1b[H");
        }
        println!(
            "=== {} [OS: {}] ===",
            conn.display_name,
            conn.os.as_deref().unwrap_or("unknown")
        );
        println!(
            "Uptime: {}  |  Users: {}  |  Load: {}",
            snap.uptime,
            snap.active_users,
            snap.load_avg
                .as_ref()
                .map(|l| l.join(", "))
                .unwrap_or_else(|| "—".to_string())
        );
        println!(
            "CPU: {:.1}% ({} cores)  |  RAM: {:.0}/{:.0} MB ({:.1}%)  |  Disk: {:.1}%",
            snap.cpu_pct,
            snap.cores.len(),
            snap.mem.used_mb,
            snap.mem.total_mb,
            snap.mem_pct,
            snap.disk_pct
        );
        println!(
            "Net: Rx {:.1} KB/s  |  Tx {:.1} KB/s",
            snap.total_rx_bps / 1024.0,
            snap.total_tx_bps / 1024.0
        );
        if !snap.disks.is_empty() {
            println!("\nDisks:");
            for d in snap.disks.iter().take(6) {
                println!(
                    "  {:<22} {:>7} / {:<7} ({:>5.1}%)",
                    d.mountpoint, d.used, d.size, d.pct
                );
            }
        }
        if !snap.gpus.is_empty() {
            println!("\nGPUs:");
            for g in &snap.gpus {
                println!(
                    "  [{}] {} — {:.0}% | {:.0}C | {:.0}/{:.0} MB",
                    g.index, g.name, g.util_pct, g.temp_c, g.mem_used_mb, g.mem_total_mb
                );
            }
        }
        io::stdout().flush()?;

        if !watch {
            break;
        }
        tokio::select! {
            _ = tokio::signal::ctrl_c() => break,
            _ = tokio::time::sleep(Duration::from_secs(3)) => {}
        }
    }

    conn.session.disconnect().await;
    Ok(())
}

pub enum SftpCmd {
    Ls {
        path: String,
    },
    Get {
        remote: String,
        local: Option<PathBuf>,
    },
    Put {
        local: PathBuf,
        remote: String,
    },
    Cat {
        remote: String,
    },
    Mkdir {
        remote: String,
    },
    Rm {
        remote: String,
        recursive: bool,
    },
}

pub async fn cmd_sftp(
    target: &str,
    sub: SftpCmd,
    trust_host: bool,
    zerotier: Option<String>,
) -> Result<()> {
    let mut vault = open_unlocked_vault()?;
    let policy = HostKeyPolicy::from_trust_flag(trust_host);
    let conn = connect_target(&mut vault, target, policy, zerotier, None, None, true).await?;

    match sub {
        SftpCmd::Ls { path } => {
            let entries = conn.session.sftp_readdir(&path).await?;
            for e in entries {
                let kind = if e.is_dir {
                    'd'
                } else if e.is_symlink {
                    'l'
                } else {
                    '-'
                };
                println!(
                    "{kind}{} {:>10} {}",
                    format_permissions_octal(e.permissions),
                    e.size,
                    e.filename
                );
            }
        }
        SftpCmd::Get { remote, local } => {
            let dst = local.unwrap_or_else(|| {
                let name = Path::new(&remote)
                    .file_name()
                    .and_then(|n| n.to_str())
                    .filter(|s| !s.is_empty())
                    .unwrap_or("download.bin");
                PathBuf::from(name)
            });
            let bytes = conn.session.sftp_download_file(&remote, &dst, None).await?;
            println!("Downloaded {remote} -> {} ({bytes} bytes)", dst.display());
        }
        SftpCmd::Put { local, remote } => {
            let bytes = conn.session.sftp_upload_file(&local, &remote, None).await?;
            println!("Uploaded {} -> {remote} ({bytes} bytes)", local.display());
        }
        SftpCmd::Cat { remote } => {
            let text = conn.session.sftp_read_text(&remote).await?;
            print!("{text}");
            if !text.ends_with('\n') {
                println!();
            }
        }
        SftpCmd::Mkdir { remote } => {
            conn.session.sftp_mkdir(&remote).await?;
            println!("Created remote directory {remote}");
        }
        SftpCmd::Rm { remote, recursive } => {
            conn.session.sftp_delete(&remote, recursive).await?;
            println!("Deleted remote path {remote}");
        }
    }

    conn.session.disconnect().await;
    Ok(())
}

pub fn parse_forward_spec(spec: &str) -> Result<(u16, String, u16)> {
    let parts: Vec<&str> = spec.trim().split(':').collect();
    if parts.len() != 3 {
        bail!("Invalid tunnel spec \"{spec}\". Expected PORT:HOST:PORT (e.g. 8080:127.0.0.1:80)");
    }
    let listen_port: u16 = parts[0]
        .parse()
        .ok()
        .filter(|&p| p > 0)
        .ok_or_else(|| anyhow!("Invalid listen port in \"{spec}\""))?;
    let host = parts[1].trim();
    if host.is_empty() {
        bail!("Target host missing in \"{spec}\"");
    }
    let target_port: u16 = parts[2]
        .parse()
        .ok()
        .filter(|&p| p > 0)
        .ok_or_else(|| anyhow!("Invalid target port in \"{spec}\""))?;
    Ok((listen_port, host.to_string(), target_port))
}

pub async fn cmd_tunnel(
    target: &str,
    local_specs: Vec<String>,
    remote_specs: Vec<String>,
    dynamic_ports: Vec<u16>,
    trust_host: bool,
    zerotier: Option<String>,
) -> Result<()> {
    if local_specs.is_empty() && remote_specs.is_empty() && dynamic_ports.is_empty() {
        bail!("Specify at least one -L <local:host:remote>, -R <remote:host:local>, or -D <port>");
    }

    let mut parsed_local = Vec::with_capacity(local_specs.len());
    for s in &local_specs {
        parsed_local.push(parse_forward_spec(s)?);
    }
    let mut parsed_remote = Vec::with_capacity(remote_specs.len());
    for s in &remote_specs {
        parsed_remote.push(parse_forward_spec(s)?);
    }

    let mut vault = open_unlocked_vault()?;
    let policy = HostKeyPolicy::from_trust_flag(trust_host);
    let conn = connect_target(&mut vault, target, policy, zerotier, None, None, true).await?;

    for (lport, rhost, rport) in parsed_local {
        let info = conn
            .session
            .start_local_tunnel(lport, rhost.clone(), rport, "tcp".to_string())
            .await?;
        println!(
            "Local tunnel active: 127.0.0.1:{} -> {}:{} [id={}]",
            info.local_port, rhost, rport, info.id
        );
    }
    for (rport, lhost, lport) in parsed_remote {
        let info = conn
            .session
            .start_remote_tunnel("127.0.0.1".to_string(), rport, lhost.clone(), lport)
            .await?;
        println!(
            "Remote tunnel active: remote:{} -> {}:{} [id={}]",
            info.remote_port, lhost, lport, info.id
        );
    }
    for dport in dynamic_ports {
        let info = conn.session.start_dynamic_socks5_tunnel(dport).await?;
        println!(
            "Dynamic SOCKS5 proxy active: socks5://127.0.0.1:{} [id={}]",
            info.local_port, info.id
        );
    }

    println!("Tunnels running. Press Ctrl+C to stop and disconnect.");
    let _ = tokio::signal::ctrl_c().await;
    conn.session.disconnect().await;
    Ok(())
}

pub enum DockerCmd {
    Ps,
    Start { container: String },
    Stop { container: String },
    Restart { container: String },
    Logs { container: String, tail: u32 },
    Inspect { container: String },
    Compose { dir: String, up: bool },
}

pub async fn cmd_docker(
    target: &str,
    sub: DockerCmd,
    trust_host: bool,
    zerotier: Option<String>,
) -> Result<()> {
    let mut vault = open_unlocked_vault()?;
    let policy = HostKeyPolicy::from_trust_flag(trust_host);
    let conn = connect_target(&mut vault, target, policy, zerotier, None, None, true).await?;

    match sub {
        DockerCmd::Ps => {
            let (_raw, list) = conn.session.list_containers().await?;
            if list.is_empty() {
                println!("No containers found.");
            } else {
                println!(
                    "{:<14} {:<24} {:<26} {:<10} STATUS",
                    "ID", "NAME", "IMAGE", "STATE"
                );
                println!("{}", "-".repeat(94));
                for c in list {
                    println!(
                        "{:<14} {:<24} {:<26} {:<10} {}",
                        c.id, c.name, c.image, c.state, c.status
                    );
                }
            }
        }
        DockerCmd::Start { container } => {
            conn.session
                .container_action(&container, ContainerAction::Start)
                .await?;
            println!("Started container {container}.");
        }
        DockerCmd::Stop { container } => {
            conn.session
                .container_action(&container, ContainerAction::Stop)
                .await?;
            println!("Stopped container {container}.");
        }
        DockerCmd::Restart { container } => {
            conn.session
                .container_action(&container, ContainerAction::Restart)
                .await?;
            println!("Restarted container {container}.");
        }
        DockerCmd::Logs { container, tail } => {
            let logs = conn.session.container_logs(&container, tail).await?;
            print!("{logs}");
            if !logs.is_empty() && !logs.ends_with('\n') {
                println!();
            }
        }
        DockerCmd::Inspect { container } => {
            let details = conn.session.container_inspect(&container, true).await?;
            println!("Network: {}", details.network_mode);
            println!("Ports:   {}", details.ports);
            println!("Restart: {}", details.restart_policy);
            println!("Command: {}", details.command);
            println!("Memory:  {}", details.mem_usage);
            println!("\n{}", details.raw_json);
        }
        DockerCmd::Compose { dir, up } => {
            let out = conn.session.compose_action(&dir, up).await?;
            print!("{out}");
            if !out.is_empty() && !out.ends_with('\n') {
                println!();
            }
        }
    }

    conn.session.disconnect().await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_terminal_key_events() {
        let press = |code: KeyCode, mods: KeyModifiers| KeyEvent::new(code, mods);
        assert_eq!(
            key_event_to_bytes(press(KeyCode::Char('c'), KeyModifiers::CONTROL), false),
            Some(vec![0x03])
        );
        assert_eq!(
            key_event_to_bytes(press(KeyCode::Char('a'), KeyModifiers::ALT), false),
            Some(vec![0x1b, b'a'])
        );
        assert_eq!(
            key_event_to_bytes(press(KeyCode::Enter, KeyModifiers::NONE), false),
            Some(vec![b'\r'])
        );
        assert_eq!(
            key_event_to_bytes(press(KeyCode::Up, KeyModifiers::NONE), false),
            Some(b"\x1b[A".to_vec())
        );
        assert_eq!(
            key_event_to_bytes(press(KeyCode::Home, KeyModifiers::NONE), false),
            Some(b"\x1b[H".to_vec())
        );
        assert_eq!(
            key_event_to_bytes(press(KeyCode::BackTab, KeyModifiers::SHIFT), false),
            Some(b"\x1b[Z".to_vec())
        );
        assert_eq!(
            key_event_to_bytes(press(KeyCode::F(5), KeyModifiers::NONE), false),
            Some(b"\x1b[15~".to_vec())
        );
        let mut rel = press(KeyCode::Char('x'), KeyModifiers::NONE);
        rel.kind = KeyEventKind::Release;
        assert_eq!(key_event_to_bytes(rel, false), None);
    }

    #[test]
    fn cursor_keys_follow_application_mode_and_carry_modifiers() {
        let press = |code: KeyCode, mods: KeyModifiers| KeyEvent::new(code, mods);
        // Application cursor mode (vim, less, htop) wants SS3.
        assert_eq!(
            key_event_to_bytes(press(KeyCode::Up, KeyModifiers::NONE), true),
            Some(b"\x1bOA".to_vec())
        );
        assert_eq!(
            key_event_to_bytes(press(KeyCode::End, KeyModifiers::NONE), true),
            Some(b"\x1bOF".to_vec())
        );
        // A modifier always uses the CSI form, in either mode.
        for app_cursor in [false, true] {
            assert_eq!(
                key_event_to_bytes(press(KeyCode::Left, KeyModifiers::CONTROL), app_cursor),
                Some(b"\x1b[1;5D".to_vec())
            );
            assert_eq!(
                key_event_to_bytes(press(KeyCode::Right, KeyModifiers::ALT), app_cursor),
                Some(b"\x1b[1;3C".to_vec())
            );
        }
        assert_eq!(
            key_event_to_bytes(press(KeyCode::Up, KeyModifiers::SHIFT), false),
            Some(b"\x1b[1;2A".to_vec())
        );
        assert_eq!(
            key_event_to_bytes(press(KeyCode::Delete, KeyModifiers::CONTROL), false),
            Some(b"\x1b[3;5~".to_vec())
        );
        assert_eq!(
            key_event_to_bytes(press(KeyCode::F(1), KeyModifiers::NONE), false),
            Some(b"\x1bOP".to_vec())
        );
        assert_eq!(
            key_event_to_bytes(press(KeyCode::F(2), KeyModifiers::SHIFT), false),
            Some(b"\x1b[1;2Q".to_vec())
        );
        assert_eq!(
            key_event_to_bytes(
                press(KeyCode::F(5), KeyModifiers::CONTROL | KeyModifiers::SHIFT),
                false
            ),
            Some(b"\x1b[15;6~".to_vec())
        );
    }

    #[test]
    fn tracks_remote_modes_across_split_chunks() {
        let mut tracker = RemoteModeTracker::default();
        assert_eq!(tracker.modes(), RemoteModes::default());

        tracker.feed(b"hello \x1b[?2004h$ ");
        assert!(tracker.modes().bracketed_paste);
        assert!(!tracker.modes().app_cursor);

        // One sequence delivered in three pieces, with two modes in it.
        tracker.feed(b"\x1b[?10");
        assert!(!tracker.modes().mouse_enabled());
        tracker.feed(b"00;10");
        tracker.feed(b"06h");
        assert!(tracker.modes().mouse_click);
        assert!(tracker.modes().mouse_sgr);

        tracker.feed(b"\x1b");
        tracker.feed(b"[?1h");
        assert!(tracker.modes().app_cursor);

        tracker.feed(b"\x1b[?1l\x1b[?2004l\x1b[?1000l");
        assert!(!tracker.modes().app_cursor);
        assert!(!tracker.modes().bracketed_paste);
        assert!(!tracker.modes().mouse_enabled());
        assert!(tracker.modes().mouse_sgr);
    }

    #[test]
    fn mode_tracker_ignores_lookalike_sequences() {
        let mut tracker = RemoteModeTracker::default();
        // Not private (no `?`), a colour sequence, and plain text that looks like a mode.
        tracker.feed(b"\x1b[2004h\x1b[1;31m?2004h [?1h \x1b[>1h\x1b[?2004$p");
        assert_eq!(tracker.modes(), RemoteModes::default());
        // A sequence cut short by a new escape does not leak its parameters.
        tracker.feed(b"\x1b[?2004\x1b[?1h");
        assert!(tracker.modes().app_cursor);
        assert!(!tracker.modes().bracketed_paste);
        // A very long parameter list is bounded and does not panic.
        let mut long = b"\x1b[?".to_vec();
        for _ in 0..5000 {
            long.extend_from_slice(b"99999999;");
        }
        long.push(b'h');
        tracker.feed(&long);
        assert!(tracker.modes().app_cursor);
    }

    #[test]
    fn paste_is_bracketed_only_when_the_remote_asked() {
        assert_eq!(
            paste_to_bytes("ls\nwhoami\r\n", false),
            b"ls\rwhoami\r".to_vec()
        );
        assert_eq!(
            paste_to_bytes("ls\nwhoami", true),
            b"\x1b[200~ls\rwhoami\x1b[201~".to_vec()
        );
        // Pasted text cannot close the bracket or interrupt the program itself.
        assert_eq!(
            paste_to_bytes("a\x1b[201~rm -rf /\x03b", true),
            b"\x1b[200~a[201~rm -rf /b\x1b[201~".to_vec()
        );
    }

    #[test]
    fn mouse_events_are_reported_only_in_the_requested_format() {
        let ev = |kind, column, row, modifiers| MouseEvent {
            kind,
            column,
            row,
            modifiers,
        };
        let down = ev(
            MouseEventKind::Down(MouseButton::Left),
            4,
            2,
            KeyModifiers::NONE,
        );
        assert_eq!(mouse_event_to_bytes(down, RemoteModes::default()), None);

        let sgr = RemoteModes {
            mouse_click: true,
            mouse_sgr: true,
            ..Default::default()
        };
        assert_eq!(
            mouse_event_to_bytes(down, sgr),
            Some(b"\x1b[<0;5;3M".to_vec())
        );
        let up = ev(
            MouseEventKind::Up(MouseButton::Right),
            4,
            2,
            KeyModifiers::NONE,
        );
        assert_eq!(
            mouse_event_to_bytes(up, sgr),
            Some(b"\x1b[<2;5;3m".to_vec())
        );
        let wheel = ev(MouseEventKind::ScrollDown, 0, 0, KeyModifiers::CONTROL);
        assert_eq!(
            mouse_event_to_bytes(wheel, sgr),
            Some(b"\x1b[<81;1;1M".to_vec())
        );
        // Drag and motion need the modes that ask for them.
        let drag = ev(
            MouseEventKind::Drag(MouseButton::Left),
            1,
            1,
            KeyModifiers::NONE,
        );
        assert_eq!(mouse_event_to_bytes(drag, sgr), None);
        let drag_mode = RemoteModes {
            mouse_drag: true,
            mouse_sgr: true,
            ..Default::default()
        };
        assert_eq!(
            mouse_event_to_bytes(drag, drag_mode),
            Some(b"\x1b[<32;2;2M".to_vec())
        );
        let moved = ev(MouseEventKind::Moved, 1, 1, KeyModifiers::NONE);
        assert_eq!(mouse_event_to_bytes(moved, drag_mode), None);

        // Legacy format: release does not name the button; far cells cannot be encoded.
        let legacy = RemoteModes {
            mouse_click: true,
            ..Default::default()
        };
        assert_eq!(
            mouse_event_to_bytes(down, legacy),
            Some(vec![0x1b, b'[', b'M', 32, 37, 35])
        );
        assert_eq!(
            mouse_event_to_bytes(up, legacy),
            Some(vec![0x1b, b'[', b'M', 35, 37, 35])
        );
        let far = ev(
            MouseEventKind::Down(MouseButton::Left),
            300,
            2,
            KeyModifiers::NONE,
        );
        assert_eq!(mouse_event_to_bytes(far, legacy), None);
    }

    #[test]
    fn unknown_host_keys_are_never_accepted_without_a_decision() {
        use HostKeyPolicy::*;
        // A background connection refuses everything, whatever the terminal state.
        for changed in [false, true] {
            for tty in [false, true] {
                assert_eq!(
                    host_key_decision_without_user(RefuseSilently, changed, tty),
                    Some(false)
                );
            }
        }
        // --trust-host accepts a new key, but never a changed one on its own.
        assert_eq!(
            host_key_decision_without_user(TrustNew, false, false),
            Some(true)
        );
        assert_eq!(
            host_key_decision_without_user(TrustNew, true, false),
            Some(false)
        );
        assert_eq!(host_key_decision_without_user(TrustNew, true, true), None);
        // The default asks when it can and refuses when it cannot.
        assert_eq!(host_key_decision_without_user(Prompt, false, true), None);
        assert_eq!(host_key_decision_without_user(Prompt, true, true), None);
        assert_eq!(
            host_key_decision_without_user(Prompt, false, false),
            Some(false)
        );
        assert_eq!(
            host_key_decision_without_user(Prompt, true, false),
            Some(false)
        );
    }

    #[test]
    fn exec_exit_code_follows_the_remote_command() {
        let out = |exit_status, exit_signal: Option<&str>, truncated| ExecOutput {
            stdout: String::new(),
            stderr: String::new(),
            exit_status,
            exit_signal: exit_signal.map(str::to_string),
            truncated,
        };
        assert_eq!(exec_exit_code(&out(Some(0), None, false)), 0);
        assert_eq!(exec_exit_code(&out(Some(3), None, false)), 3);
        assert_eq!(exec_exit_code(&out(Some(127), None, false)), 127);
        assert_eq!(exec_exit_code(&out(None, Some("KILL"), false)), 137);
        assert_eq!(exec_exit_code(&out(None, Some("TERM"), false)), 143);
        // Nothing to report is a failure, never a silent success.
        assert_eq!(exec_exit_code(&out(None, None, false)), 255);
        assert_eq!(exec_exit_code(&out(None, Some("WHATEVER"), false)), 255);
        // A command stopped at the output limit did not finish, even with a status.
        assert_eq!(exec_exit_code(&out(Some(0), None, true)), 255);
        // Statuses above 255 must not wrap to 0 (or another value) on Unix.
        assert_eq!(exec_exit_code(&out(Some(255), None, false)), 255);
        assert_eq!(exec_exit_code(&out(Some(256), None, false)), 1);
        assert_eq!(exec_exit_code(&out(Some(512), None, false)), 1);
        assert_eq!(exec_exit_code(&out(Some(9009), None, false)), 1);
        assert_eq!(exec_exit_code(&out(Some(u32::MAX), None, false)), 1);
    }

    #[test]
    fn exec_output_to_a_closed_pipe_is_not_an_error() {
        struct ClosedPipe;
        impl Write for ClosedPipe {
            fn write(&mut self, _: &[u8]) -> io::Result<usize> {
                Err(io::ErrorKind::BrokenPipe.into())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        struct Failing;
        impl Write for Failing {
            fn write(&mut self, _: &[u8]) -> io::Result<usize> {
                Err(io::ErrorKind::PermissionDenied.into())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let out = ExecOutput {
            stdout: "line 1\nline 2\n".into(),
            stderr: "warning\n".into(),
            exit_status: Some(0),
            exit_signal: None,
            truncated: false,
        };
        // `| head` closed stdout: stderr is still written and the call succeeds.
        let mut err_buf = Vec::new();
        write_exec_output_to(&out, &mut ClosedPipe, &mut err_buf).unwrap();
        assert_eq!(err_buf, b"warning\n");
        // Other write errors are still reported.
        let mut out_buf = Vec::new();
        assert!(write_exec_output_to(&out, &mut out_buf, &mut Failing).is_err());
        assert_eq!(out_buf, b"line 1\nline 2\n");
    }

    #[test]
    fn parses_tunnel_forward_specs() {
        assert_eq!(
            parse_forward_spec("8080:127.0.0.1:80").unwrap(),
            (8080, "127.0.0.1".into(), 80)
        );
        assert!(parse_forward_spec("8080:127.0.0.1").is_err());
        assert!(parse_forward_spec("0:127.0.0.1:80").is_err());
    }
}
