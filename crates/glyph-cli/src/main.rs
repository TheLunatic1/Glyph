mod self_update;
mod ssh_client;
mod tui;
mod vault_ops;

use anyhow::Result;
use clap::{CommandFactory, Parser, Subcommand};
use ssh_client::{DockerCmd, SftpCmd};
use std::io::IsTerminal;
use std::path::PathBuf;

#[derive(Parser, Debug)]
#[command(
    name = "glyph-cli",
    version,
    about = "Glyph CLI/TUI — SSH, SFTP, ZeroTier, Tunnel, Docker & Telemetry (companion to Glyph Desktop GUI)"
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Subcommand, Debug)]
enum Commands {
    /// Launch interactive full-screen terminal UI (default when run with no arguments)
    Tui,
    /// Launch the full Glyph Desktop GUI window
    #[command(visible_alias = "ui")]
    Gui,
    /// View or change the default Glyph launch mode (`gui` or `tui`)
    Mode {
        /// Optional mode to set: `gui` (Desktop UI, default) or `tui` (Terminal UI)
        mode: Option<String>,
    },
    /// List saved servers in Glyph Vault
    #[command(visible_alias = "list")]
    Ls {
        /// Output JSON instead of a formatted table
        #[arg(long)]
        json: bool,
    },
    /// Add a new server to Glyph Vault
    Add {
        /// Friendly server alias (defaults to host)
        #[arg(long, default_value = "")]
        name: String,
        /// Target hostname or IP address
        #[arg(long)]
        host: String,
        /// SSH username
        #[arg(long, default_value = "root")]
        user: String,
        /// SSH port
        #[arg(long, default_value_t = 22)]
        port: u16,
        /// Optional SSH private key file path
        #[arg(long)]
        key: Option<String>,
        /// Optional Vault SSH key name or ID
        #[arg(long)]
        vault_key: Option<String>,
        /// Optional 16-hex-char ZeroTier Network ID
        #[arg(long)]
        zerotier: Option<String>,
        /// Optional bastion / ProxyJump saved server name or ID
        #[arg(long)]
        jump: Option<String>,
        /// Optional host group name or ID
        #[arg(long)]
        group: Option<String>,
        /// Tags (repeatable: --tag prod --tag eu)
        #[arg(long = "tag")]
        tags: Vec<String>,
        /// Prompt securely for SSH password
        #[arg(short = 'p', long)]
        password: bool,
        /// Enable SSH Agent Forwarding (-A)
        #[arg(long)]
        agent_forward: bool,
    },
    /// Remove a saved server from Glyph Vault
    #[command(visible_aliases = ["remove", "delete"])]
    Rm {
        /// Server name, ID, or host
        target: String,
        /// Skip confirmation prompt
        #[arg(short = 'y', long)]
        yes: bool,
    },
    /// Open an interactive SSH terminal session
    #[command(visible_alias = "ssh")]
    Connect {
        /// Saved server name/ID or ad-hoc user@host[:port]
        target: String,
        /// Auto-trust unknown host keys (still blocks key mismatches)
        #[arg(long)]
        trust_host: bool,
        /// Override or specify a ZeroTier Network ID
        #[arg(long)]
        zerotier: Option<String>,
        /// Override SSH private key file path
        #[arg(short = 'i', long)]
        key: Option<String>,
        /// Override SSH port
        #[arg(short = 'p', long)]
        port: Option<u16>,
    },
    /// Execute a remote command non-interactively over SSH (or ZeroTier)
    #[command(visible_alias = "run")]
    Exec {
        /// Saved server name/ID or ad-hoc user@host[:port]
        target: String,
        /// Auto-trust unknown host keys
        #[arg(long)]
        trust_host: bool,
        /// Override or specify a ZeroTier Network ID
        #[arg(long)]
        zerotier: Option<String>,
        /// Override SSH private key file path
        #[arg(short = 'i', long)]
        key: Option<String>,
        /// Override SSH port
        #[arg(short = 'p', long)]
        port: Option<u16>,
        /// Command and arguments to run on the remote server
        #[arg(required = true, trailing_var_arg = true, allow_hyphen_values = true)]
        command: Vec<String>,
    },
    /// Show live server CPU, memory, disk, network, and GPU telemetry
    Stats {
        /// Saved server name/ID or ad-hoc user@host[:port]
        target: String,
        /// Refresh telemetry every 3 seconds until Ctrl+C
        #[arg(short = 'w', long)]
        watch: bool,
        #[arg(long)]
        trust_host: bool,
        #[arg(long)]
        zerotier: Option<String>,
    },
    /// Run SFTP file operations on a remote host
    Sftp {
        /// Saved server name/ID or ad-hoc user@host[:port]
        target: String,
        #[arg(long)]
        trust_host: bool,
        #[arg(long)]
        zerotier: Option<String>,
        #[command(subcommand)]
        action: SftpSub,
    },
    /// Start Local (-L), Remote (-R), or Dynamic SOCKS5 (-D) SSH tunnels
    Tunnel {
        /// Saved server name/ID or ad-hoc user@host[:port]
        target: String,
        /// Local forward: local_port:remote_host:remote_port
        #[arg(short = 'L', long = "local")]
        local: Vec<String>,
        /// Remote forward: remote_port:local_host:local_port
        #[arg(short = 'R', long = "remote")]
        remote: Vec<String>,
        /// Dynamic SOCKS5 proxy port
        #[arg(short = 'D', long = "dynamic")]
        dynamic: Vec<u16>,
        #[arg(long)]
        trust_host: bool,
        #[arg(long)]
        zerotier: Option<String>,
    },
    /// Manage Docker / Podman containers and Compose stacks on a remote host
    Docker {
        /// Saved server name/ID or ad-hoc user@host[:port]
        target: String,
        #[arg(long)]
        trust_host: bool,
        #[arg(long)]
        zerotier: Option<String>,
        #[command(subcommand)]
        action: DockerSub,
    },
    /// List configured host groups
    Groups,
    /// Manage Vault SSH keys
    Keys {
        #[command(subcommand)]
        action: KeysSub,
    },
    /// Manage trusted SSH known hosts
    KnownHosts {
        #[command(subcommand)]
        action: KnownHostsSub,
    },
    /// Import servers from OpenSSH config or an encrypted .glyph server export
    Import {
        #[command(subcommand)]
        source: ImportSub,
    },
    /// Export saved servers to an encrypted .glyph file (server entries only, not a full backup)
    Export {
        /// Output .glyph file path
        file: PathBuf,
    },
    /// Show Glyph built-in ZeroTier node ID and storage path
    #[command(visible_alias = "zt")]
    Zerotier,
    /// Check or configure AI Agent MCP integration (`glyph-mcp`)
    Mcp {
        #[command(subcommand)]
        action: McpSub,
    },
    /// Check for updates or upgrade Glyph in-place from GitHub Releases (SHA-256 verified)
    Update {
        /// Only check if a newer release is available without installing
        #[arg(long)]
        check: bool,
        /// Also install/update Glyph Desktop GUI alongside CLI
        #[arg(long)]
        desktop: bool,
        /// Update only the CLI binary even if Desktop is installed
        #[arg(long)]
        cli_only: bool,
        /// Skip interactive confirmation prompt
        #[arg(short = 'y', long)]
        yes: bool,
    },
    /// Install or launch the Glyph Desktop GUI app from the terminal
    Desktop {
        #[command(subcommand)]
        action: DesktopSub,
    },
    /// Uninstall Glyph CLI and/or Desktop binaries from this system
    Uninstall {
        /// Uninstall only the Desktop + MCP binaries (keep CLI)
        #[arg(long)]
        desktop: bool,
        /// Uninstall CLI, Desktop, and MCP binaries
        #[arg(long)]
        all: bool,
        /// Skip confirmation prompt
        #[arg(short = 'y', long)]
        yes: bool,
        /// Also remove encrypted Vault and ZeroTier node data
        #[arg(long)]
        purge_data: bool,
    },
    /// Show version, binary paths, and Vault location
    Version,
}

#[derive(Subcommand, Debug)]
enum SftpSub {
    /// List remote directory entries
    Ls {
        #[arg(default_value = ".")]
        path: String,
    },
    /// Download a remote file to local disk
    Get {
        remote: String,
        local: Option<PathBuf>,
    },
    /// Upload a local file to remote path
    Put { local: PathBuf, remote: String },
    /// Print remote UTF-8 file contents to stdout
    Cat { remote: String },
    /// Create a remote directory
    Mkdir { remote: String },
    /// Delete a remote file or directory
    Rm {
        remote: String,
        #[arg(short = 'r', long)]
        recursive: bool,
    },
}

#[derive(Subcommand, Debug)]
enum DockerSub {
    /// List all containers
    Ps,
    /// Start a container
    Start { container: String },
    /// Stop a container
    Stop { container: String },
    /// Restart a container
    Restart { container: String },
    /// Fetch container logs
    Logs {
        container: String,
        #[arg(long, default_value_t = 100)]
        tail: u32,
    },
    /// Inspect a container
    Inspect { container: String },
    /// Run `docker compose up -d` or `down` in a remote directory
    Compose {
        dir: String,
        /// Run `down` instead of `up -d`
        #[arg(long)]
        down: bool,
    },
}

#[derive(Subcommand, Debug)]
enum KeysSub {
    /// List SSH keys stored in Vault
    List,
    /// Generate a new SSH keypair inside Vault
    Generate {
        name: String,
        #[arg(long, default_value = "ed25519")]
        algo: String,
        #[arg(long)]
        passphrase: bool,
    },
    /// Print the OpenSSH public key for a Vault key
    Pub { target: String },
}

#[derive(Subcommand, Debug)]
enum KnownHostsSub {
    /// List trusted host fingerprints
    List,
    /// Remove a trusted host fingerprint (`host:port`)
    Rm { host_port: String },
}

#[derive(Subcommand, Debug)]
enum ImportSub {
    /// Import hosts from ~/.ssh/config (or a custom file)
    SshConfig { path: Option<PathBuf> },
    /// Import hosts from an encrypted .glyph server export
    Vault { file: PathBuf },
}

#[derive(Subcommand, Debug)]
enum McpSub {
    /// Show detected AI agents and `glyph-mcp` status
    Status,
    /// Configure `glyph_mcp` for antigravity, claude, claudecode, cursor, vscode, or all
    Install {
        #[arg(default_value = "all")]
        client: String,
    },
}

#[derive(Subcommand, Debug)]
enum DesktopSub {
    /// Download and install Glyph Desktop + MCP from GitHub Releases
    Install {
        /// On Linux, install standalone Glyph.AppImage instead of tarball binaries
        #[arg(long)]
        appimage: bool,
    },
    /// Launch installed Glyph Desktop GUI in the background
    Launch,
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();

    let Some(cmd) = cli.command else {
        if std::io::stdin().is_terminal() && std::io::stdout().is_terminal() {
            return tui::run().await;
        }
        Cli::command().print_help()?;
        println!();
        return Ok(());
    };

    match cmd {
        Commands::Tui => tui::run().await,
        Commands::Gui => self_update::cmd_desktop_launch(),
        Commands::Mode { mode } => self_update::cmd_mode(mode),
        Commands::Ls { json } => vault_ops::cmd_ls(json),
        Commands::Add {
            name,
            host,
            user,
            port,
            key,
            vault_key,
            zerotier,
            jump,
            group,
            tags,
            password,
            agent_forward,
        } => vault_ops::cmd_add(
            name,
            host,
            user,
            port,
            key,
            vault_key,
            zerotier,
            jump,
            group,
            tags,
            password,
            agent_forward,
        ),
        Commands::Rm { target, yes } => vault_ops::cmd_rm(&target, yes),
        Commands::Connect {
            target,
            trust_host,
            zerotier,
            key,
            port,
        } => ssh_client::cmd_connect(&target, trust_host, zerotier, key, port).await,
        Commands::Exec {
            target,
            trust_host,
            zerotier,
            key,
            port,
            command,
        } => {
            // Like `ssh host cmd`: end with the remote command's exit status, or 255 when
            // the connection itself failed, so scripts can tell the two apart.
            let code = match ssh_client::cmd_exec(
                &target, &command, trust_host, zerotier, key, port,
            )
            .await
            {
                Ok(code) => code,
                Err(e) => {
                    eprintln!("glyph-cli: {e:#}");
                    ssh_client::EXIT_TRANSPORT_FAILURE
                }
            };
            if code != 0 {
                use std::io::Write;
                let _ = std::io::stdout().flush();
                let _ = std::io::stderr().flush();
                std::process::exit(code);
            }
            Ok(())
        }
        Commands::Stats {
            target,
            watch,
            trust_host,
            zerotier,
        } => ssh_client::cmd_stats(&target, watch, trust_host, zerotier).await,
        Commands::Sftp {
            target,
            trust_host,
            zerotier,
            action,
        } => {
            let sub = match action {
                SftpSub::Ls { path } => SftpCmd::Ls { path },
                SftpSub::Get { remote, local } => SftpCmd::Get { remote, local },
                SftpSub::Put { local, remote } => SftpCmd::Put { local, remote },
                SftpSub::Cat { remote } => SftpCmd::Cat { remote },
                SftpSub::Mkdir { remote } => SftpCmd::Mkdir { remote },
                SftpSub::Rm { remote, recursive } => SftpCmd::Rm { remote, recursive },
            };
            ssh_client::cmd_sftp(&target, sub, trust_host, zerotier).await
        }
        Commands::Tunnel {
            target,
            local,
            remote,
            dynamic,
            trust_host,
            zerotier,
        } => ssh_client::cmd_tunnel(&target, local, remote, dynamic, trust_host, zerotier).await,
        Commands::Docker {
            target,
            trust_host,
            zerotier,
            action,
        } => {
            let sub = match action {
                DockerSub::Ps => DockerCmd::Ps,
                DockerSub::Start { container } => DockerCmd::Start { container },
                DockerSub::Stop { container } => DockerCmd::Stop { container },
                DockerSub::Restart { container } => DockerCmd::Restart { container },
                DockerSub::Logs { container, tail } => DockerCmd::Logs { container, tail },
                DockerSub::Inspect { container } => DockerCmd::Inspect { container },
                DockerSub::Compose { dir, down } => DockerCmd::Compose { dir, up: !down },
            };
            ssh_client::cmd_docker(&target, sub, trust_host, zerotier).await
        }
        Commands::Groups => vault_ops::cmd_groups(),
        Commands::Keys { action } => match action {
            KeysSub::List => vault_ops::cmd_keys_list(),
            KeysSub::Generate {
                name,
                algo,
                passphrase,
            } => vault_ops::cmd_keys_generate(&name, &algo, passphrase),
            KeysSub::Pub { target } => vault_ops::cmd_keys_pub(&target),
        },
        Commands::KnownHosts { action } => match action {
            KnownHostsSub::List => vault_ops::cmd_known_hosts_list(),
            KnownHostsSub::Rm { host_port } => vault_ops::cmd_known_hosts_rm(&host_port),
        },
        Commands::Import { source } => match source {
            ImportSub::SshConfig { path } => vault_ops::cmd_import_ssh_config(path),
            ImportSub::Vault { file } => vault_ops::cmd_import_vault(file),
        },
        Commands::Export { file } => vault_ops::cmd_export_vault(file),
        Commands::Zerotier => vault_ops::cmd_zerotier_info(),
        Commands::Mcp { action } => match action {
            McpSub::Status => self_update::cmd_mcp_status(),
            McpSub::Install { client } => self_update::cmd_mcp_install(&client),
        },
        Commands::Update {
            check,
            desktop,
            cli_only,
            yes,
        } => self_update::cmd_update(check, desktop, cli_only, yes).await,
        Commands::Desktop { action } => match action {
            DesktopSub::Install { appimage } => self_update::cmd_desktop_install(appimage).await,
            DesktopSub::Launch => self_update::cmd_desktop_launch(),
        },
        Commands::Uninstall {
            desktop,
            all,
            yes,
            purge_data,
        } => self_update::cmd_uninstall(desktop, all, yes, purge_data),
        Commands::Version => self_update::cmd_version(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_core_cli_subcommands() {
        let c1 =
            Cli::try_parse_from(["glyph", "connect", "home", "--zerotier", "b9a18a606ff2dd95"])
                .unwrap();
        assert!(matches!(c1.command, Some(Commands::Connect { .. })));

        let c2 =
            Cli::try_parse_from(["glyph", "exec", "root@10.0.0.1", "--", "uname", "-a"]).unwrap();
        match c2.command {
            Some(Commands::Exec {
                target, command, ..
            }) => {
                assert_eq!(target, "root@10.0.0.1");
                assert_eq!(command, vec!["uname", "-a"]);
            }
            other => panic!("Unexpected command: {other:?}"),
        }

        let c3 = Cli::try_parse_from([
            "glyph",
            "sftp",
            "prod",
            "put",
            "./app.tar.gz",
            "/tmp/app.tar.gz",
        ])
        .unwrap();
        assert!(matches!(c3.command, Some(Commands::Sftp { .. })));

        let c4 = Cli::try_parse_from([
            "glyph",
            "tunnel",
            "prod",
            "-L",
            "8080:127.0.0.1:80",
            "-D",
            "1080",
        ])
        .unwrap();
        assert!(matches!(c4.command, Some(Commands::Tunnel { .. })));

        let c5 = Cli::try_parse_from(["glyph", "update", "--check"]).unwrap();
        assert!(matches!(
            c5.command,
            Some(Commands::Update { check: true, .. })
        ));

        let c6 = Cli::try_parse_from(["glyph-cli", "desktop", "install", "--appimage"]).unwrap();
        assert!(matches!(
            c6.command,
            Some(Commands::Desktop {
                action: DesktopSub::Install { appimage: true }
            })
        ));

        let c7 = Cli::try_parse_from(["glyph-cli", "gui"]).unwrap();
        assert!(matches!(c7.command, Some(Commands::Gui)));

        let c8 = Cli::try_parse_from(["glyph-cli", "mode", "gui"]).unwrap();
        match c8.command {
            Some(Commands::Mode { mode }) => assert_eq!(mode.as_deref(), Some("gui")),
            other => panic!("Unexpected command: {other:?}"),
        }
    }
}
