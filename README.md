<div align="center">

<img src="logo.png" alt="Glyph Logo" width="112" />

# Glyph

**SSH client, server telemetry dashboard, dual-pane SFTP manager, Docker/Podman console, VNC-over-SSH viewer, and 36-tool MCP host for AI agents — a desktop application written in Rust.**

*Made by [TheLunatic1 (Salman Toha)](https://github.com/TheLunatic1)* · **v3.0.10** · Apache-2.0

<p>
  <a href="https://github.com/TheLunatic1/Glyph/releases"><img src="https://img.shields.io/github/v/release/TheLunatic1/Glyph?style=flat-square&color=6366f1" alt="Latest Release" /></a>
  <a href="https://github.com/TheLunatic1/Glyph/actions/workflows/ci.yml"><img src="https://img.shields.io/github/actions/workflow/status/TheLunatic1/Glyph/ci.yml?branch=main&style=flat-square&label=CI%20(Win%20%7C%20Mac%20%7C%20Linux)" alt="CI Status" /></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/License-Apache--2.0-10b981?style=flat-square" alt="Apache-2.0 License" /></a>
  <a href="https://github.com/TheLunatic1/glyph-app"><img src="https://img.shields.io/badge/Companion-Glyph%20Mobile%20APK-3b82f6?style=flat-square" alt="Glyph Mobile" /></a>
</p>

<img src="preview.png" alt="Glyph Desktop Preview" width="880" />

</div>

---

> **Looking for the legacy Electron v2 codebase?** It is preserved on the [`legacy-electron`](https://github.com/TheLunatic1/Glyph/tree/legacy-electron) branch (`v2.7.6`). Starting with **v3.0.0**, `main` is a rewrite in Rust with no Node.js or Chromium runtime and no OpenSSL. It is not 100% Rust: see [Native (non-Rust) components](#native-non-rust-components) for what is not.

---

## Table of Contents

1. [Features](#features)
2. [Installation & Downloads](#installation--downloads)
3. [AI Agent Integration (MCP — 36 Tools)](#ai-agent-integration-mcp--36-tools)
4. [Security, Privacy & Cryptography](#security-privacy--cryptography)
5. [Workspace Architecture](#workspace-architecture)
6. [Building from Source](#building-from-source)
7. [Automated CI/CD & Releases](#automated-cicd--releases)
8. [Contributing & License](#contributing--license)

---

## Features

### SSH, Host Management & Authentication
- **Host Groups, Tags & Reusable Identities:** Organize servers into collapsible nested host groups with cascading identity, jump-host, default port, and tag inheritance. A host whose Username or Port is left empty takes it from its identity or group, and the form shows which value will be used.
- **SSH Authentication:** Connect via Vault-managed **Ed25519 / RSA-4096 / ECDSA-P256** keys, external private key files (OpenSSH format, and classic PEM keys such as PKCS#1, PKCS#8 and SEC1, for example AWS `.pem` files), passwords, system **SSH Agent** (`openssh-ssh-agent` / Pageant / `SSH_AUTH_SOCK`), **ProxyJump**, **SSH Agent Forwarding (`-A`)**, configurable keepalive, custom environment variables, startup commands, and **TCP/UDP Port Knocking**.
- **Password servers with a key attached:** A server set to **Password (or Auto-Detect)** signs in with its password first and then tries an attached key; if the server does not accept passwords, the key goes first. A missing or unreadable key is skipped. A server set to use a key reports an error if that key is missing.
- **One-time codes:** When a server asks for a verification code or another keyboard-interactive answer, the desktop app shows the server's prompt in a dialog and `glyph-cli` asks on the terminal. A saved password is only sent to a prompt that asks for a password.
- **Known Hosts:** See [Host keys](#host-keys).
- **Reconnect:** When a connection drops, the server window stays open in a disconnected state with a **Reconnect** button, and unsaved text in the remote file editor is kept.
- **Importers:** Import hosts from OpenSSH `~/.ssh/config` (with `Include`, wildcard `Host` defaults, `Match all` / `Match host`, and `ProxyJump` to another imported host; first value wins, as in OpenSSH), PuTTY `.reg` exports (UTF-16 as written by `regedit`, or UTF-8), CSV (quoted fields, any column order with a header row), or the DigitalOcean / Hetzner Cloud / Tailscale APIs (all result pages). OpenSSH entries without a `User` get your local login name; PuTTY and CSV entries without one still default to `root`.
- **`.glyph` server export/import:** A password-encrypted file (scrypt + AES-256-GCM) that carries **server entries only**. It does not contain Vault SSH keys, identities, groups, secrets or snippets, so it is a way to move host entries, not a full backup. Each entry carries the username, port, password and jump host the server really uses, including those it takes from an identity or a group, so **the file contains passwords**; the export dialog says so and names the servers whose SSH key is not included. Importing removes links to keys, identities, groups and jump hosts that are not in your vault, links jump hosts that are in the same file, and lists what each server still needs. Glyph Mobile, a separate project, uses the same file format.

### Terminal & Quick Sessions
- **Multi-Tab & Split Panes (`alacritty_terminal` + `iced` canvas):** 24-bit truecolor terminal, scrollback search, copy/paste, and theme presets. The UI is drawn by `iced`, which renders on the GPU through `wgpu` where a compatible adapter is available.
- **Works with full-screen programs:** Glyph answers the terminal queries programs send (cursor position, device attributes, colours), supports bracketed paste and mouse reporting (`vim`, `htop`, `tmux` and similar can use the mouse; hold **Shift** to select text instead), and on the alternate screen the mouse wheel scrolls the program. Combining characters and dim text are drawn; italic text is drawn upright because no italic font is bundled. Requests from the server to set your clipboard (OSC 52) are ignored.
- **Shortcuts:** **Ctrl+C** copies only while text is selected and otherwise interrupts the program. **Ctrl+Shift+C / V / F** (Cmd+C / V / F on macOS) always copy, paste and search. **Shift+Insert** and **Shift+Right-click** paste; a plain right-click copies the selection and never pastes. Plain **Ctrl+V** and **Ctrl+F** are passed to full-screen programs, but at a normal shell prompt Glyph still uses them for paste and search.
- **Paste safety:** A multi-line paste into a program that has not enabled bracketed paste, or any multi-line paste while Broadcast Input is on, asks before it is sent.
- **Broadcast Input & Regex Highlights:** Mirror keystrokes across window tabs or all open server windows (a banner shows while it is on), and apply configurable regex color-highlighting rules to logs/prompts.
- **Session Recording:** Export sessions in **asciinema v2 (`.cast`)** format (with terminal size and resize events) or plain `.log` transcripts, with optional per-host auto-logging. Recordings are created as new files readable only by you on Linux/macOS.
- **Quick Launch Windows:** **Local Shell** (`pwsh` / `powershell` / `bash` / `zsh`), **Serial/UART** consoles (`COM` / `ttyUSB` / `ttyACM`), and **Telnet** clients.
- **Global Command Palette (`Ctrl+K` / `Cmd+K`):** Fuzzy launcher across servers, open windows, groups, Local/Serial/Telnet sessions, SSH keys, identities, importers, and the app lock.

### Live Telemetry, SFTP, Containers, Tunnels & VNC
- **Server Dashboard (Linux hosts):** Per-core CPU usage, memory & swap breakdown, disk partitions (the headline figure is the `/` filesystem), network interface Rx/Tx rates, and thermal sensors. GPU metrics come from `nvidia-smi` when it is installed on the server; otherwise AMD cards are read from sysfs and Intel GPUs are listed by name without metrics. The statistics script runs under `sh`. Until the first reading arrives, or when the server cannot provide statistics, the dashboard says so instead of showing zeros.
- **Dual-Pane SFTP & Remote-to-Remote Streaming:** Side-by-side **Remote ↔ Local** or **Remote ↔ Peer Server** browser, breadcrumbs, drag-and-drop file uploads (dropped folders are skipped and named), a transfer queue that runs up to three transfers per window and can cancel any of them, inline `chmod`/rename/delete with confirmation, and a built-in remote file editor (**Ctrl+S** saves; closing it with unsaved changes asks first). Uploads, editor saves and downloads go to a hidden temporary file (`.<name>.glyph-part-<id>`) that replaces the target only when complete, so a failed or cancelled transfer leaves the existing file as it was. (If the server does not allow creating that temporary file, Glyph writes in place as before.) Downloading to a local folder that already has the file asks whether to replace it or keep both. Server-to-server transfers are streamed through Glyph without being written to local disk.
- **Docker / Podman & Compose:** Searchable container list, `start` / `stop` / `restart`, resource limit updates, inspect & live stats, container logs viewer (a polled tail, not a live stream), and `compose up -d` / `down` (down asks first). Success is decided by the command's exit status.
- **Port Forwarding (`-L`, `-R`, `-D` SOCKS5):** Local forwarding, Remote forwarding, RFC 1928 Dynamic SOCKS5 proxies, and saved per-host auto-start tunnel profiles. Tunnels are TCP. Local and SOCKS tunnels listen on `127.0.0.1`. A remote (`-R`) tunnel asks the server to listen on `127.0.0.1` unless you enter another address in **Server listens on**; this also applies to rules saved by earlier versions, which used `0.0.0.0`.
- **VNC over SSH:** RFB 3.8 remote desktop client (written in Rust) tunneled over SSH `direct-tcpip`. Authentication: none or VNC password. Encodings: Raw, CopyRect, Zlib, ZRLE and Hextile, with desktop resizing. Clipboard transfer, Tight encoding and VeNCrypt/Apple/RealVNC authentication are not supported.
- **Start VNC (Linux servers):** One button on the VNC tab sets up a VNC server and connects to it. Glyph first reads what the server has: the distribution, the package manager (`apt-get`, `dnf`, `pacman` or `zypper`), whether `x11vnc` and TigerVNC's `Xvnc` are installed and start, who is signed in, and which desktops can run on X11. Nothing is changed by this. It then offers what fits:
  - **Show the login screen / Show *user*'s desktop:** shares the screen that is already there with `x11vnc`. Someone at the computer sees the same. Only X11 screens can be shared; a Wayland desktop cannot.
  - **Open a separate desktop for *user*:** starts TigerVNC `Xvnc` with a desktop of its own in memory (the first desktop listed in `/usr/share/xsessions`, or Xfce if there is none). Nothing shows on the computer's screen.

  Before anything is installed, Glyph shows the exact command it will run as root (through `sudo -n` when you do not sign in as root) and waits for **Install and start**. When an installed VNC program has an update, Glyph shows the update command and asks; **Not now, just start** skips it. On Arch-based systems an install or update is always a full system upgrade (`pacman -Syu`), because installing a single package on an out-of-date system can leave programs that do not start. The VNC server listens on `127.0.0.1` only, uses a new random password each time (kept on the server while it runs, readable only by root and the user the desktop belongs to, and never saved by Glyph), and is reached through the SSH connection. **Disconnect** and closing the window stop it. A server left running stops by itself: a shared screen when the viewer leaves, or after 2 minutes if no viewer connects; a separate desktop after 10 minutes without a viewer. Start VNC finds a desktop Glyph started earlier and offers to connect to it again or stop it.

  Tested on Manjaro (KDE Plasma, SDDM login screen on X11; both ways, with Xfce for the separate desktop), and in containers of Ubuntu 24.04, Debian 12, Fedora 45, AlmaLinux 9 (EPEL), openSUSE Leap 15.6 and Arch Linux, where the install commands for `x11vnc` and TigerVNC were run and a separate session was started and stopped; the Xfce package names were checked there without installing. Start VNC needs a Linux server, root or password-less `sudo`, and one of the four package managers. Other servers get a message saying why. Start VNC is not available to agents through MCP.
- **Optional built-in ZeroTier:** Reach hosts on a ZeroTier network without installing ZeroTier One, using the embedded `libzt` library (C++; see [Native (non-Rust) components](#native-non-rust-components)).
- **App Lock & Encrypted Sync:** An optional [App Lock](#app-lock) passcode screen, and optional [sync](#sync) of an encrypted vault snapshot to a local or cloud-synced folder or a WebDAV server.

---

## Installation & Downloads

Prebuilt installers and binaries for **Windows**, **macOS (Apple Silicon + Intel Universal)**, and **Linux** are published on [GitHub Releases](https://github.com/TheLunatic1/Glyph/releases):

| Platform | Artifacts |
|---|---|
| **Windows (x64)** | `Glyph-Setup-<version>.exe` *(Desktop GUI + Terminal CLI/TUI + MCP installer)*, `Glyph-v<version>-windows-x64.exe` *(standalone Desktop GUI)*, `Glyph-v<version>-windows-x64-cli.exe` *(standalone Terminal CLI/TUI)*, `Glyph-v<version>-windows-x64.zip` *(contains `Glyph.exe`, `glyph-cli.exe`, `glyph-mcp.exe`)* |
| **macOS (Universal)** | `Glyph-v<version>-macos-universal.dmg`, `Glyph-v<version>-macos-universal.zip` *(contains `Glyph.app` with `Glyph` GUI, `glyph-cli` & `glyph-mcp`)*, `Glyph-v<version>-macos-universal-cli.tar.gz` |
| **Linux (x64)** | `Glyph-v<version>-linux-x64.AppImage`, `Glyph-v<version>-linux-x64.tar.gz` *(contains `glyph-desktop`, `glyph-mcp`, `glyph-cli`)*, `Glyph-v<version>-linux-x64-cli.tar.gz` *(headless terminal CLI & TUI)*, and the package `glyph-ssh` as `.deb`, `.rpm` and pacman package |

These are the only platforms with release builds: Windows x64, macOS (universal Apple Silicon + Intel), and Linux x64. Every release also has a `SHA256SUMS.txt` listing the SHA-256 of each file.

**Linux versions:** releases after 3.0.4 run on systems with glibc 2.35 or newer, such as Ubuntu 22.04 and Debian 12; built-in ZeroTier needs glibc 2.38 (Ubuntu 24.04, Debian 13). The 3.0.4 desktop app needs glibc 2.43 (Ubuntu 26.04, Fedora 44, Arch). `ldd --version` shows yours.

Release binaries are **not code-signed**: there is no Authenticode signature on Windows, and the macOS app is ad-hoc signed without Apple notarization (see below).

The Windows installer does not stop other programs. If Glyph is running during an interactive install, it tells you what will be disconnected and lets you cancel; a `glyph-cli` or `glyph-mcp` that is in use keeps running and the new copy is used the next time it starts.

### Linux: Install with apt, dnf, zypper or pacman

From version 3.0.9, add Glyph's package repository once:

```bash
curl -fsSL https://glyph.nratlabs.com/linux | sudo sh
```

Then install Glyph like any other package. It updates together with the rest of the system:

```bash
sudo apt install glyph-ssh       # Ubuntu, Debian, Linux Mint
sudo dnf install glyph-ssh       # Fedora
sudo zypper install glyph-ssh    # openSUSE
sudo pacman -Syu glyph-ssh       # Arch, Manjaro
```

The package is called `glyph-ssh` because other programs already use the name `glyph`. It holds the desktop app, `glyph-cli` and `glyph-mcp`, for x86_64. The [setup script](website/public/linux) installs no program: it adds the repository and the key that signs its package lists. To undo it, run `curl -fsSL https://glyph.nratlabs.com/linux | sudo sh -s -- --remove`. A copy installed this way does not replace its own files; Glyph shows the package manager's command when there is a new version. How it is built is in [`packaging/linux`](packaging/linux/README.md).

### Desktop GUI + Terminal CLI / TUI — Your Choice

Glyph ships both interfaces so you can use whichever fits your workflow:
- **Desktop GUI (`Glyph.exe` / `Glyph.app` / `glyph-desktop`):** The default when launching Glyph — graphical workspace, multi-tab terminal, dual-pane SFTP, VNC-over-SSH, tunnels, and live telemetry charts. Click **Terminal UI (TUI)** under Quick Launch (or change your default under **Settings → Interface & Mode**) anytime. Starting Glyph a second time brings the running window forward instead of opening another copy.
- **Terminal CLI & TUI (`glyph-cli`, plus `glyph` symlink on Linux/macOS):** Keyboard-driven terminal TUI and scriptable CLI that does not link the GUI toolkit. Press **`g`** inside the TUI (or run `glyph-cli gui`) anytime to open the Desktop GUI. In the TUI, stopping or restarting a container asks you to press **`y`** to confirm.

The desktop app and `glyph-cli` share one vault file. Each change takes a lock on the file and re-reads it first, so the two do not overwrite each other's changes, and the desktop app picks up changes made by the CLI within a few seconds. Use the same Glyph version for both.

### Linux / macOS Terminal One-Liner & Headless CLI / TUI (`glyph-cli`)

Install, update, and run Glyph from the terminal without downloading installers in a browser:

```bash
# Headless terminal CLI & interactive TUI only (no GUI/X11/Wayland packages needed)
curl -fsSL https://raw.githubusercontent.com/TheLunatic1/Glyph/main/scripts/install.sh | bash

# Full Desktop GUI + MCP server + CLI from the terminal
curl -fsSL https://raw.githubusercontent.com/TheLunatic1/Glyph/main/scripts/install.sh | bash -s -- --desktop

# AppImage Desktop + CLI on Linux
curl -fsSL https://raw.githubusercontent.com/TheLunatic1/Glyph/main/scripts/install.sh | bash -s -- --appimage
```

Piping a script from the network into a shell runs whatever that URL serves. If you prefer, download [`scripts/install.sh`](scripts/install.sh), read it, and run it locally.

`install.sh` checks every download against the release's `SHA256SUMS.txt` and installs nothing if that file cannot be fetched, does not list the file, or does not match. `--insecure-skip-checksum` skips the check only when no checksum is available; a mismatch always stops the install. It creates the `glyph` shortcut only if that name is free or is already a Glyph shortcut, and leaves any other file called `glyph` alone.

Common terminal commands (`glyph-cli` works on all OSes; `install.sh` also links `glyph` on Linux/macOS):

```bash
glyph-cli                              # Launch interactive Ratatui TUI (press 'g' inside to open Desktop GUI)
glyph-cli gui                          # Launch the full Glyph Desktop GUI window
glyph-cli mode gui                     # Set default launch mode (`gui` default, or `tui`)
glyph-cli ls                           # List saved Vault hosts
glyph-cli connect myserver             # Interactive SSH (supports ProxyJump & built-in ZeroTier)
glyph-cli exec myserver -- uptime -p   # Run a remote command
glyph-cli sftp myserver put a.tgz /tmp # SFTP upload/download/ls/cat/mkdir/rm
glyph-cli tunnel myserver -L 8080:127.0.0.1:80 -D 1080
glyph-cli docker myserver ps           # Inspect & control Docker/Podman/Compose
glyph-cli stats myserver --watch       # Live CPU/RAM/Disk/Net/GPU dashboard
glyph-cli desktop install              # Install/update Desktop GUI from CLI later
glyph-cli update                       # In-place self-update from GitHub Releases
glyph-cli uninstall --all              # Uninstall binaries (keeps Vault unless --purge-data)
```

`glyph-cli exec` writes the remote command's standard output to stdout and its standard error to stderr, and exits with the remote command's exit status (128 + the signal number if it was killed by a signal, 255 if the connection failed or no status was reported, 130 if you pressed Ctrl+C). Output is printed when the command finishes, not as it runs, and stdin is not forwarded. `glyph-cli connect` translates your key presses into terminal input rather than passing raw bytes, so a few unusual key combinations may not reach the remote program.

### Updates

The desktop app checks GitHub Releases for a newer version a few seconds after it starts (you can turn this off in **Settings → Interface & Mode**) and on demand in **Settings → Updates**; it shows the release notes and download progress and offers **Restart & Install**. `glyph-cli update` does the same from the terminal. GitHub's API allows 60 requests an hour per internet connection; when it does not answer, Glyph reads the newest version and its files from the release pages on `github.com` instead, without the release notes. Existing **Glyph v2.7.6 (Electron)** users receive an upgrade prompt via `latest.yml` / `latest-mac.yml` / `latest-linux.yml`.

What the update check does and does not prove:
- The downloaded file's SHA-256 is compared with the `SHA256SUMS.txt` published in the **same** GitHub release, once after the download and again just before the installer or new binary is run. If the release has no `SHA256SUMS.txt`, the file is not listed in it, or the hash does not match, **the update is not installed**.
- This is an **integrity check**: it catches a corrupted, truncated or swapped download. It is **not authentication**. Releases and the checksum file are not cryptographically signed, so the check cannot tell you who built a binary; someone who could replace a release's files could replace its `SHA256SUMS.txt` too. Trust in an update rests on HTTPS and on the security of the GitHub repository and its release pipeline.

If an update fails to apply after Glyph has closed, the previous version is started again and the next launch shows what went wrong (the note is kept in `~/.glyph/last-update-error.txt` until it is shown).

### macOS First Launch (Gatekeeper)
`Glyph.app` is ad-hoc signed without paid Apple notarization, so macOS shows *"Apple could not verify 'Glyph' is free of malware"* on first launch from GitHub Downloads:
1. Drag `Glyph.app` to **`/Applications`**.
2. Either go to **System Settings → Privacy & Security** and click **Open Anyway**, or run:
   ```bash
   xattr -cr /Applications/Glyph.app
   ```

---

## AI Agent Integration (MCP — 36 Tools)

Glyph ships a standalone stdio MCP server (`glyph-mcp` / `glyph-mcp.exe`). It talks to the desktop app over a loopback HTTP API (`127.0.0.1:15354`) authenticated with a bearer token stored at `~/.glyph/mcp_token`. The desktop app writes a new token each time it starts, and `glyph-mcp` checks that the program on the port knows the token before sending it. If the desktop app is not running, `glyph-mcp` starts it (set `GLYPH_NO_AUTOLAUNCH=1` to prevent that).

**Read this before connecting an agent.** Giving an AI agent access to Glyph gives it the access of your saved SSH logins:

- **Access levels.** **Settings → AI Agents (MCP) → Agent access** is `Off`, `Read-only` or `Full`. `Read-only` lets an agent list your saved servers and read files, statistics, container logs and similar; `Full` adds running commands, writing and deleting files, tunnels and container actions. New installations start at `Read-only`. Installations that already had an MCP client set up for Glyph when this setting was introduced start at `Full` so they keep working; lower it if you do not need it.
- **Full means a shell on every saved server.** At `Full`, an agent can run any command on any saved server as the saved user (often `root`), or on a whole group at once. Glyph has no command filter or per-command confirmation. Anything that can put text in front of the agent (command output, a file, a log line written by a web visitor) can try to steer it ("prompt injection"), and a steered agent acts with your logins. Keep your MCP client's per-call approval on and use `Read-only` unless a task needs more.
- **Read-only still reads.** A read-only agent can read any file the saved login can read, including keys and passwords stored on the server.
- **Host keys.** An agent cannot accept a server's host key that Glyph has never seen; connect to that server once in the app first, or opt in to automatic trust in Settings. A changed host key is always refused.
- **App lock.** While the App Lock screen is up, every agent request is refused until you unlock.
- **What you see.** When an agent connects to a server, that server's window opens (without being forced to the front). Commands and their output appear in its **`AI Agent`** terminal tab, file, tunnel and container actions switch to the matching tab, and agent activity is written to the activity log.

The exact boundaries, limits and error codes are documented in [`docs/MCP.md`](docs/MCP.md); see also [`SECURITY.md`](SECURITY.md).

### 1-Click In-App Setup
Open Glyph → **Settings → AI Agents (MCP)** and click **Auto-Install** next to:
- **Antigravity IDE** (`~/.gemini/config/mcp_config.json`)
- **Claude Desktop** (`claude_desktop_config.json`; on Windows the Microsoft Store app's own copy of that file when it exists, or when there is no regular one)
- **Claude Code CLI** (`~/.claude.json`)
- **Cursor** (`~/.cursor/mcp.json`)
- **VS Code** (`~/.copilot/mcp-config.json`, or `$COPILOT_HOME/mcp-config.json`, under `mcpServers`: the user file VS Code documents for its default Copilot agent. An entry Glyph or VS Code kept in `settings.json` or the default profile's `mcp.json` is removed. VS Code versions without the Copilot harness do not read this file; for those, use **Custom / Manual Setup** with the `servers` format and `Code/User/mcp.json`)

The installer changes only Glyph's own entry, keeps the rest of the file (including comments), and first saves a copy next to it named `<file>.glyph-backup-<time>`. If it cannot read or parse a file, it leaves the file unchanged and shows the entry to add by hand. Or use the **Custom / Manual Setup** panel to target any custom MCP JSON file. Full schema & visualization details live in [`docs/MCP.md`](docs/MCP.md).

<details>
<summary><strong>All 36 Exposed MCP Tools (Click to expand)</strong></summary>

| Category | Tools |
|---|---|
| **Servers & Terminal** | `glyph_list_servers`, `glyph_connect_server`, `glyph_disconnect_server`, `glyph_execute_command`, `glyph_get_server_stats` |
| **SFTP File Manager** | `glyph_read_file`, `glyph_write_file`, `glyph_sftp_list`, `glyph_sftp_mkdir`, `glyph_sftp_rename`, `glyph_sftp_chmod`, `glyph_sftp_delete`, `glyph_sftp_transfer` |
| **SSH Tunnels** | `glyph_list_tunnels`, `glyph_start_tunnel`, `glyph_start_remote_tunnel`, `glyph_start_socks_tunnel`, `glyph_stop_tunnel` |
| **Containers & Compose** | `glyph_list_containers`, `glyph_container_logs`, `glyph_container_inspect`, `glyph_container_action`, `glyph_compose_action` |
| **Commands & Packages** | `glyph_list_commands`, `glyph_add_command`, `glyph_remove_command`, `glyph_list_snippet_packages`, `glyph_add_snippet_package` |
| **Groups & Vault Metadata** | `glyph_list_groups`, `glyph_run_group_command`, `glyph_list_ssh_keys`, `glyph_list_identities`, `glyph_list_known_hosts` |
| **Secrets & VNC** | `glyph_list_secrets` *(names/IDs only)*, `glyph_add_secret`, `glyph_open_vnc` |

</details>

---

## Security, Privacy & Cryptography

To report a vulnerability, and for the threat model and a past repository incident, see [`SECURITY.md`](SECURITY.md). Glyph has **not** had an independent security audit.

- **Local-first, no telemetry:** There is no analytics, crash reporting or account. Your vault lives in a local file. The requests the app does make without being asked are listed below.
- **Cryptography:** `aes-gcm` (AES-256-GCM for vault secrets, `.glyph` exports and sync snapshots), `argon2` and `scrypt` (key derivation and passcode hashing), `zeroize` (clearing key material from memory; decrypted passwords and other secrets are ordinary strings while in use and are not reliably cleared), and the OS keychain through `keyring` (with a local key-file fallback where no keychain is available). SSH and TLS use `russh` and `rustls` with [`ring`](https://github.com/briansmith/ring) as the crypto provider. `ring` is a Rust crate whose primitives are implemented in C and assembly. No OpenSSL and no `aws-lc` are used.
- **Pre-release dependency:** SSH key generation and parsing use `ssh-key` `0.7.0-rc.12`, a release candidate.
- **MCP boundaries:** The MCP tools do not return decrypted secret values or SSH private keys and do not edit or delete saved hosts. At the `Full` access level they do run commands and modify files on connected servers. See [AI Agent Integration](#ai-agent-integration-mcp--36-tools) and [`docs/MCP.md`](docs/MCP.md).

### Vault data at rest

The vault is one JSON file, `glyph_vault_v3.json`, in Glyph's data folder (the operating system's per-user application data directory). Inside it:

- **Encrypted with AES-256-GCM:** saved server and identity passwords and key passphrases, Vault SSH private keys, secret values and the WebDAV password. (VNC passwords are not saved. The one-time password of a server started with **Start VNC** is kept only on that server while it runs.)
- **Not encrypted:** everything else, including host names, addresses, user names, ports, groups, tags, environment variables set for a host, port-knocking sequences, saved command snippets, known host fingerprints and settings. Private key text placed directly in a server's or identity's key field (for example from a Glyph Mobile `.glyph` import) instead of in the Vault key store is also stored unencrypted. The App Lock passcode is stored as an Argon2 hash. The file has no integrity protection of its own: someone who can edit it can change these values (including turning the App Lock off).

Where the encryption key is kept (**Settings → Security & Hosts** shows which one is in use):

- **Normally:** a random key in the operating system's credential store (Windows Credential Manager, macOS Keychain, or the Secret Service on Linux). Any program running as your user can usually ask for it.
- **No credential store available:** a key file, `.vault_key.bin`, in the data folder. It is protected only by file permissions (owner-only on Linux and macOS; on Windows, the permissions of your user profile). If you set the environment variable `GLYPH_VAULT_PASSPHRASE` before starting Glyph, the key file is instead encrypted with a key derived from that passphrase (Argon2id), and Glyph needs the same variable every time it starts. Key files written by Glyph 3.0.3 and earlier are converted to the new format the first time they are used, and the original is kept as `.vault_key.bin.v1.bak`.

If the key that encrypted the vault cannot be found, Glyph stops with an explanation and changes nothing; it does not create a second key behind your back. The desktop app then offers **Continue with a new key**, which keeps your hosts but leaves values encrypted with the lost key unreadable; `GLYPH_VAULT_ALLOW_NEW_KEY=1` does the same for the CLI.

Every save writes a temporary file and renames it over the vault, and the previous version is kept as `glyph_vault_v3.json.bak`. If the vault file is damaged or was written by a newer Glyph, Glyph does not open it as an empty vault: it shows an error, copies a damaged file aside as `glyph_vault_v3.json.corrupt-<time>`, and the desktop app offers **Restore last good backup**.

### App Lock

The optional App Lock (**Settings → Security & Hosts**) is a passcode screen in front of the app. While it is up, Glyph's windows are hidden behind the lock screen, user actions are ignored, the tray's server list is disabled, the vault is not reloaded, every agent (MCP) request is refused, and passwords typed into open forms are cleared. It can lock after a period of inactivity. New passcodes need at least 8 characters. After 5 wrong attempts Glyph makes you wait, starting at 30 seconds and doubling up to 15 minutes; the count is kept in the vault, so restarting does not reset it. `glyph-cli` asks for the same passcode.

What it does not do: it does not encrypt the vault, and the vault key is loaded before the passcode is asked for. It does not close open SSH sessions or stop tunnels (including tunnels an agent started), and it does not protect the vault file, the key or the API token from another program running under your account.

### Host keys

- **Desktop app:** the first time you connect to a server, Glyph shows its key's SHA-256 fingerprint and asks before trusting it. If a server's key differs from the saved one, the dialog warns you and shows both fingerprints. Accepted keys are saved in the vault's known-hosts list (**Settings → Security & Hosts**). The prompt waits up to 10 minutes, and that time is not counted against the connection timeout.
- **`glyph-cli`:** asks on the terminal in the same situations. Without a terminal (for example in a script) it refuses. `--trust-host` accepts and saves a never-seen key without asking, but a changed key still needs confirmation. The TUI's background Stats and Docker panes never accept a new or changed key; open an SSH session from the TUI once to confirm it.
- **AI agents (API / MCP):** a never-seen key is refused unless you enable automatic trust for agents in **Settings → AI Agents (MCP)**; a changed key is always refused. See [`docs/MCP.md`](docs/MCP.md#host-keys).
- Known hosts are not part of sync, so a host key trusted on one computer is not trusted on another.

### Sync

**Settings → E2EE Vault Sync** can merge your vault with an encrypted snapshot file kept in a folder (for example one synced by a cloud drive) or on a WebDAV server. Sync runs when you start it; there is no background sync.

- **Encryption:** the snapshot is encrypted on your machine with a key derived from a sync passphrase you choose (scrypt, then AES-256-GCM). A new snapshot needs a passphrase of at least 8 characters. The snapshot is only as strong as that passphrase.
- **Contents:** servers with their passwords and passphrases, groups, identities, Vault SSH keys (including private keys), per-server secrets, snippet packages and highlight rules. Not included: known host keys, per-server command snippets, the App Lock and other settings.
- **Merging:** each record is compared by when it was last changed. The newer copy wins, and a deletion is carried to other devices unless the record was edited later there. Device clocks therefore matter. The same server saved separately on two devices is kept twice.
- **WebDAV:** only `https://` addresses are accepted, including after redirects. An `http://` address works for `localhost`, or after you tick **Allow an http:// address** (or set `GLYPH_SYNC_ALLOW_INSECURE_HTTP=1`), in which case the WebDAV password is sent unencrypted. Concurrent uploads from two devices are detected and the merge is retried.
- **Compatibility:** snapshots written by this version use a new format that Glyph 3.0.3 cannot read; update every device that syncs.

### Network requests Glyph makes on its own

Apart from the connections you start yourself (SSH, SFTP, tunnels, VNC, ZeroTier, WebDAV sync, cloud importers, checking for and downloading an update), Glyph makes these requests without being asked:

| Request | When | Sent | How to turn it off |
|---|---|---|---|
| `GET https://api.github.com/repos/TheLunatic1/Glyph/releases/latest` | A few seconds after the desktop GUI starts | Your IP address and a Glyph user-agent, to GitHub. If the API does not answer, the same goes to the release pages on `github.com` | Untick **Check GitHub for a new Glyph version when the app starts** in **Settings → Interface & Mode**, or start Glyph with the environment variable `GLYPH_DISABLE_AUTO_UPDATE=1` |
| The same release check | When the terminal TUI (`glyph-cli` with no arguments) starts | Same as above | No switch yet; block `api.github.com` and `github.com` for the process, or use the non-interactive `glyph-cli <command>` forms, which do not check |
| `GET https://cdn.jsdelivr.net/gh/devicons/devicon/icons/<os>/<os>-original.svg` (or `-plain.svg`) | When a saved server's detected OS has no built-in icon and the icon is not cached yet | Your IP address and the OS name (for example `rockylinux`), to the jsDelivr CDN | Untick **Download operating system icons** in **Settings → Interface & Mode**. Icons are cached on disk, so each is requested once |

The two desktop settings are stored in `desktop_prefs.json` in Glyph's data folder. Opening the **Glyph Mobile** dialog also queries the GitHub Releases API for the mobile app's latest APK.

### Native (non-Rust) components

The application code in this repository is Rust. These parts of a shipped build are not:

- **`libzt` (ZeroTier, C++):** The optional built-in ZeroTier support loads the `libzt` shared library at runtime, and only when a ZeroTier feature is used. For macOS and Linux releases it is compiled with CMake in the release workflow from upstream commit `a6f6886a` (tag `1.8.10`). For Windows a **prebuilt `libzt.dll` is committed** at [`assets/libzt/win-x64/`](assets/libzt/) and embedded in the binaries; its exact upstream version is unrecorded, and the build fails if the file's SHA-256 differs from the recorded one. Before loading the library, Glyph checks that the copy it extracted to disk matches the embedded bytes. What is known about it is in [`assets/libzt/PROVENANCE.md`](assets/libzt/PROVENANCE.md). The ZeroTier node identity is stored by `libzt` in Glyph's data folder, outside the encrypted vault.
- **`ring`:** C and assembly crypto primitives, compiled by `cc` during `cargo build`.
- **System libraries:** on Linux the GUI links GTK 3 and related system libraries (tray icon and menus), plus the platform graphics and windowing stack on every OS.

---

## Workspace Architecture

```
Glyph/
├── assets/                   # IBM Plex Sans/Mono fonts, app icons, libzt (licence, provenance, prebuilt Windows DLL)
├── docs/MCP.md               # 36-tool MCP & HTTP API reference, including the agent security model
├── scripts/                  # install.sh, NSIS installer script, update-metadata generator, legacy MCP shim, and their tests
├── deny.toml                 # cargo-deny policy: advisories, licences, banned crates, allowed sources
├── .github/                  # CI, release and known-indicator tripwire workflows; Dependabot configuration
└── crates/
    ├── glyph-core/           # Vault crypto, SSH/SFTP/Tunnels, PTY/Serial/Telnet, Telemetry, Containers, Importers, Sync, ZeroTier, Updater, agent access settings
    ├── glyph-terminal/       # alacritty_terminal state, regex highlighter, mouse reporting, asciinema recorder, Iced canvas widget
    ├── glyph-vnc/            # RFB 3.8 client & Iced VNC viewport
    ├── glyph-api/            # Axum loopback REST API (127.0.0.1:15354), access levels + UI event bus
    ├── glyph-mcp/            # Standalone stdio JSON-RPC 2.0 MCP server (starts the GUI if needed)
    ├── glyph-cli/            # Terminal CLI & Ratatui TUI (`glyph-cli`)
    └── glyph-desktop/        # Cross-platform Iced multi-window app, tray, palette & modals
```

The icon font (Lucide) comes from the `lucide-icons` crate, not from `assets/`.

---

## Building from Source

A plain `cargo build` needs only a Rust toolchain with a C compiler available (for `ring`) and, on Linux, the system packages below. It does **not** need CMake, NASM, OpenSSL or `aws-lc-sys`.

What you get for ZeroTier depends on the platform:
- **Windows x64:** the committed prebuilt `libzt.dll` is embedded automatically (after its SHA-256 is checked).
- **macOS / Linux:** nothing is embedded by default. The build works, and when a ZeroTier feature is used Glyph looks for a `libzt` file next to the executable, in `../Resources` beside it, and then in `/usr/local/lib` and `/usr/lib` (Linux) or `/opt/homebrew/lib` and `/usr/local/lib` (macOS). A file found there is loaded without a hash check. If none is found, ZeroTier is unavailable. To embed it instead, build `libzt` yourself (this is the step that needs CMake and a C++ compiler; see the commands in [`release.yml`](.github/workflows/release.yml)) and set `GLYPH_LIBZT_EMBED_PATH` to the resulting `libzt.dylib` / `libzt.so` when running `cargo build`. Optionally set `GLYPH_LIBZT_EMBED_SHA256` to the file's expected SHA-256 so the build fails if it differs.

### Prerequisites
- A current stable Rust toolchain (edition 2021; CI uses the latest stable release, and no minimum version is declared)
- **Linux only (Debian/Ubuntu build deps):**
  ```bash
  sudo apt-get update && sudo apt-get install -y \
    libx11-dev libxkbcommon-dev libwayland-dev libgtk-3-dev libxdo-dev \
    libasound2-dev libdbus-1-dev libxcursor-dev libxi-dev libxinerama-dev \
    libxrandr-dev libvulkan-dev libfontconfig1-dev pkg-config
  ```

### Build & Test Commands

```bash
# Formatting (CI fails on unformatted code)
cargo fmt --all -- --check

# Strict lint check across all crates & tests
cargo clippy --workspace --all-targets -- -D warnings

# Run all unit tests + loopback SSH/SFTP, VNC-over-SSH, REST API & MCP E2E suites
cargo test --workspace

# Build optimized release binaries (glyph-desktop + glyph-cli + glyph-mcp)
cargo build --workspace --release
```

*(On Windows with constrained RAM during local debug builds, `set CARGO_PROFILE_DEV_DEBUG=0` and `-j 1` keeps `rustc` peak memory minimal.)*

---

## Automated CI/CD & Releases

- **[`ci.yml`](.github/workflows/ci.yml):** Runs on pushes and pull requests, and as the gate of every release. Jobs: `cargo fmt --check`; `cargo-deny` with [`deny.toml`](deny.toml) (RustSec advisories, licences, banned crates, crates.io as the only source); tests of `install.sh` and the release scripts plus a check that the committed `libzt.dll` has its recorded SHA-256; a compile of the NSIS installer; and, on `ubuntu-24.04`, `windows-latest` and `macos-latest`, a check that the dependency tree has no OpenSSL, `aws-lc`, `cmake`, `nasm` or `libudev` crates, `cargo clippy --workspace --all-targets -- -D warnings` and `cargo test --workspace`. All actions are pinned to commit hashes and all cargo commands use `--locked`.
- **[`release.yml`](.github/workflows/release.yml):** Runs when the version in `Cargo.toml` changes on `main` (or manually via `workflow_dispatch`). It runs the full CI for that commit, builds `libzt` for macOS and Linux from a pinned commit, compiles release binaries for **Windows**, **macOS Universal (`aarch64` + `x86_64`)**, and **Linux (`x64`)** with read-only permissions, and then, only if everything succeeded, checks that the Linux files do not need a newer C library than promised (`LINUX_GLIBC`) and that every expected file is present, writes and re-verifies `SHA256SUMS.txt`, uploads everything to a draft release, creates tag `v<version>`, and publishes. The release text is that version's section of [`RELEASE_NOTES.md`](RELEASE_NOTES.md). Published files are never replaced.
- **[`security-guard.yml`](.github/workflows/security-guard.yml) ("Known-indicator tripwire"):** A narrow tripwire, not a malware scanner. It searches every tracked file for the string indicators of one specific JavaScript dropper that was once committed to this repository (see the advisory in [`SECURITY.md`](SECURITY.md)) and for code hidden behind long runs of whitespace.
- **Dependabot** ([`.github/dependabot.yml`](.github/dependabot.yml)) proposes updates for Cargo dependencies and GitHub Actions.

---

## Contributing & License

Contributions, bug reports, and pull requests are welcome — see [`CONTRIBUTING.md`](CONTRIBUTING.md), [`CODE_OF_CONDUCT.md`](CODE_OF_CONDUCT.md), and [`AGENTS.md`](AGENTS.md). Report security issues privately through [GitHub's private vulnerability reporting](https://github.com/TheLunatic1/Glyph/security/advisories/new), not in public issues; see [`SECURITY.md`](SECURITY.md).

Glyph is licensed under the [Apache License 2.0](LICENSE); see [`NOTICE`](NOTICE). Bundled third-party components (the ZeroTier `libzt` library and the code inside it, the IBM Plex fonts, the Lucide icon font) are under their own licences, listed in [`THIRD-PARTY-NOTICES.md`](THIRD-PARTY-NOTICES.md). The release downloads do not yet include these licence files.
