use crate::vault_ops::{open_unlocked_vault, parse_adhoc_target, resolve_server};
use anyhow::{anyhow, bail, Context, Result};
use crossterm::event::{
    self, DisableBracketedPaste, EnableBracketedPaste, Event, KeyCode, KeyEvent, KeyEventKind,
    KeyModifiers,
};
use crossterm::execute;
use crossterm::terminal::{disable_raw_mode, enable_raw_mode, size};
use glyph_core::containers::ContainerAction;
use glyph_core::models::{AuthMethod, ConnectionConfig};
use glyph_core::sftp::format_permissions_octal;
use glyph_core::ssh::{HostKeyPrompt, SessionEvent, ShellEvent, SshSession};
use glyph_core::telemetry::{TelemetryTracker, GLYPH_STAT_CMD};
use glyph_core::vault::VaultManager;
use std::io::{self, IsTerminal, Read, Write};
use std::path::{Path, PathBuf};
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

/// Encodes a `crossterm` keyboard event into ANSI/VT bytes suitable for a remote PTY.
pub(crate) fn key_event_to_bytes(ev: KeyEvent) -> Option<Vec<u8>> {
    if ev.kind == KeyEventKind::Release {
        return None;
    }
    let ctrl = ev.modifiers.contains(KeyModifiers::CONTROL);
    let alt = ev.modifiers.contains(KeyModifiers::ALT);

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
        KeyCode::Up => b"\x1b[A".to_vec(),
        KeyCode::Down => b"\x1b[B".to_vec(),
        KeyCode::Right => b"\x1b[C".to_vec(),
        KeyCode::Left => b"\x1b[D".to_vec(),
        KeyCode::Home => b"\x1b[H".to_vec(),
        KeyCode::End => b"\x1b[F".to_vec(),
        KeyCode::PageUp => b"\x1b[5~".to_vec(),
        KeyCode::PageDown => b"\x1b[6~".to_vec(),
        KeyCode::Insert => b"\x1b[2~".to_vec(),
        KeyCode::Delete => b"\x1b[3~".to_vec(),
        KeyCode::F(1) => b"\x1bOP".to_vec(),
        KeyCode::F(2) => b"\x1bOQ".to_vec(),
        KeyCode::F(3) => b"\x1bOR".to_vec(),
        KeyCode::F(4) => b"\x1bOS".to_vec(),
        KeyCode::F(5) => b"\x1b[15~".to_vec(),
        KeyCode::F(6) => b"\x1b[17~".to_vec(),
        KeyCode::F(7) => b"\x1b[18~".to_vec(),
        KeyCode::F(8) => b"\x1b[19~".to_vec(),
        KeyCode::F(9) => b"\x1b[20~".to_vec(),
        KeyCode::F(10) => b"\x1b[21~".to_vec(),
        KeyCode::F(11) => b"\x1b[23~".to_vec(),
        KeyCode::F(12) => b"\x1b[24~".to_vec(),
        _ => return None,
    };

    if alt && matches!(ev.code, KeyCode::Char(_) | KeyCode::Backspace | KeyCode::Enter) {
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

pub async fn connect_target(
    vault: &mut VaultManager,
    target: &str,
    trust_host: bool,
    zerotier_override: Option<String>,
    key_override: Option<String>,
    port_override: Option<u16>,
    show_status: bool,
) -> Result<CliConnection> {
    let servers = vault.list_servers();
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
        }
    }
    if let Some(p) = port_override {
        if p > 0 {
            cfg.port = p;
        }
    }

    let known_hosts = vault.known_hosts_map();
    let (event_tx, mut event_rx) = mpsc::unbounded_channel();
    let (host_key_tx, mut host_key_rx) = mpsc::unbounded_channel::<HostKeyPrompt>();

    tokio::spawn(async move {
        while let Some(prompt) = host_key_rx.recv().await {
            let accept = if let Some(ref expected) = prompt.mismatch_expected {
                eprintln!(
                    "\nWARNING: HOST KEY MISMATCH FOR {}:{}!",
                    prompt.host, prompt.port
                );
                eprintln!("  Algorithm: {alg}", alg = prompt.algorithm);
                eprintln!("  Expected:  {expected}");
                eprintln!("  Received:  {}", prompt.fingerprint_sha256);
                if io::stdin().is_terminal() {
                    read_tty_yes_no("Continue despite possible MITM attack?")
                } else {
                    false
                }
            } else if trust_host {
                eprintln!(
                    "Trusting {} ({}) fingerprint {}",
                    prompt.host, prompt.algorithm, prompt.fingerprint_sha256
                );
                true
            } else if io::stdin().is_terminal() {
                eprintln!(
                    "\nUnknown SSH host {}:{} ({})",
                    prompt.host, prompt.port, prompt.algorithm
                );
                eprintln!("  SHA256: {}", prompt.fingerprint_sha256);
                read_tty_yes_no("Trust and save this host key?")
            } else {
                eprintln!(
                    "Refusing unknown host {}:{} in non-interactive mode (re-run with --trust-host to accept {}).",
                    prompt.host, prompt.port, prompt.fingerprint_sha256
                );
                false
            };
            let _ = prompt.responder.send(accept);
        }
    });

    let connect_fut = SshSession::connect(cfg, known_hosts, event_tx, host_key_tx);
    tokio::pin!(connect_fut);

    let outcome = loop {
        tokio::select! {
            res = &mut connect_fut => break res?,
            ev = event_rx.recv() => {
                if let Some(SessionEvent::Status(msg)) = ev {
                    if show_status {
                        eprintln!("> {msg}");
                    }
                }
            }
        }
    };

    for rec in &outcome.newly_trusted_hosts {
        let _ = vault.trust_host_key(&rec.host, rec.port, &rec.algorithm, &rec.fingerprint_sha256);
    }
    if let (Some(ref sid), Some(ref os)) = (&server_id, &outcome.os) {
        let _ = vault.update_server_os(sid, Some(os.clone()));
    }

    Ok(CliConnection {
        session: outcome.session,
        startup_command,
        display_name,
        os: outcome.os,
        event_rx,
    })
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

    let input_task = tokio::task::spawn_blocking(move || {
        while !input_cancel.is_cancelled() {
            match event::poll(Duration::from_millis(25)) {
                Ok(true) => match event::read() {
                    Ok(Event::Key(kev)) => {
                        if let Some(bytes) = key_event_to_bytes(kev) {
                            input_shell.write(bytes);
                        }
                    }
                    Ok(Event::Paste(text)) => {
                        if !text.is_empty() {
                            input_shell.write(text.into_bytes());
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

    while let Some(ev) = rx_ev.recv().await {
        match ev {
            SessionEvent::Shell(ShellEvent::Data { bytes, .. }) => {
                stdout.write_all(&bytes)?;
                stdout.flush()?;
            }
            SessionEvent::Shell(ShellEvent::Closed { .. }) => break,
            SessionEvent::Disconnected(reason) => {
                disconnect_reason = Some(reason);
                break;
            }
            SessionEvent::Stats(_) | SessionEvent::Status(_) => {}
        }
    }

    cancel.cancel();
    shell.close();
    let _ = input_task.await;
    drop(_raw_guard);
    session.disconnect().await;

    if let Some(reason) = disconnect_reason {
        if !reason.is_empty() && !reason.contains("User disconnected") {
            eprintln!("\r\n[Glyph] Session closed: {reason}");
        }
    }
    Ok(())
}

pub async fn cmd_connect(
    target: &str,
    trust_host: bool,
    zerotier: Option<String>,
    key: Option<String>,
    port: Option<u16>,
) -> Result<()> {
    let mut vault = open_unlocked_vault()?;
    let conn =
        connect_target(&mut vault, target, trust_host, zerotier, key, port, true).await?;
    run_interactive_shell(conn).await
}

pub async fn cmd_exec(
    target: &str,
    command: &[String],
    trust_host: bool,
    zerotier: Option<String>,
    key: Option<String>,
    port: Option<u16>,
) -> Result<()> {
    let cmd_str = command.join(" ");
    if cmd_str.trim().is_empty() {
        bail!("Command cannot be empty");
    }
    let mut vault = open_unlocked_vault()?;
    let conn =
        connect_target(&mut vault, target, trust_host, zerotier, key, port, true).await?;
    let out = conn.session.exec(&cmd_str).await?;
    print!("{out}");
    if !out.is_empty() && !out.ends_with('\n') {
        println!();
    }
    conn.session.disconnect().await;
    Ok(())
}

pub async fn cmd_stats(
    target: &str,
    watch: bool,
    trust_host: bool,
    zerotier: Option<String>,
) -> Result<()> {
    let mut vault = open_unlocked_vault()?;
    let conn =
        connect_target(&mut vault, target, trust_host, zerotier, None, None, true).await?;
    let mut tracker = TelemetryTracker::new();

    loop {
        let raw = conn.session.exec(GLYPH_STAT_CMD).await?;
        let snap = tracker.parse(&raw);
        if watch {
            print!("\x1b[2J\x1b[H");
        }
        println!("=== {} [OS: {}] ===", conn.display_name, conn.os.as_deref().unwrap_or("unknown"));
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
    Ls { path: String },
    Get { remote: String, local: Option<PathBuf> },
    Put { local: PathBuf, remote: String },
    Cat { remote: String },
    Mkdir { remote: String },
    Rm { remote: String, recursive: bool },
}

pub async fn cmd_sftp(
    target: &str,
    sub: SftpCmd,
    trust_host: bool,
    zerotier: Option<String>,
) -> Result<()> {
    let mut vault = open_unlocked_vault()?;
    let conn =
        connect_target(&mut vault, target, trust_host, zerotier, None, None, true).await?;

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
    let conn =
        connect_target(&mut vault, target, trust_host, zerotier, None, None, true).await?;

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
    let conn =
        connect_target(&mut vault, target, trust_host, zerotier, None, None, true).await?;

    match sub {
        DockerCmd::Ps => {
            let (_raw, list) = conn.session.list_containers().await?;
            if list.is_empty() {
                println!("No containers found.");
            } else {
                println!("{:<14} {:<24} {:<26} {:<10} STATUS", "ID", "NAME", "IMAGE", "STATE");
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
            key_event_to_bytes(press(KeyCode::Char('c'), KeyModifiers::CONTROL)),
            Some(vec![0x03])
        );
        assert_eq!(
            key_event_to_bytes(press(KeyCode::Char('a'), KeyModifiers::ALT)),
            Some(vec![0x1b, b'a'])
        );
        assert_eq!(
            key_event_to_bytes(press(KeyCode::Enter, KeyModifiers::NONE)),
            Some(vec![b'\r'])
        );
        assert_eq!(
            key_event_to_bytes(press(KeyCode::Up, KeyModifiers::NONE)),
            Some(b"\x1b[A".to_vec())
        );
        assert_eq!(
            key_event_to_bytes(press(KeyCode::Home, KeyModifiers::NONE)),
            Some(b"\x1b[H".to_vec())
        );
        assert_eq!(
            key_event_to_bytes(press(KeyCode::BackTab, KeyModifiers::SHIFT)),
            Some(b"\x1b[Z".to_vec())
        );
        assert_eq!(
            key_event_to_bytes(press(KeyCode::F(5), KeyModifiers::NONE)),
            Some(b"\x1b[15~".to_vec())
        );
        let mut rel = press(KeyCode::Char('x'), KeyModifiers::NONE);
        rel.kind = KeyEventKind::Release;
        assert_eq!(key_event_to_bytes(rel), None);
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
