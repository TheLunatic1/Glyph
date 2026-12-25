## v3.0.10 — No More Flickering Panels

### Fixes
- **Panels no longer turn dark and flicker on computers without a usable graphics card.** There Glyph is drawn by the processor, and iced's software renderer painted the shadow of a panel again at every small update, such as moving the mouse over a button. Seen on Linux with an Intel HD 2500. Panels and dialogs now have no shadow.

## v3.0.9 — Install on Linux with apt, dnf, zypper or pacman

### New
- **Glyph as a Linux package.** Add Glyph's package repository once with `curl -fsSL https://glyph.nratlabs.com/linux | sudo sh`, then install with `sudo apt install glyph-ssh`, `sudo dnf install glyph-ssh`, `sudo zypper install glyph-ssh` or `sudo pacman -Syu glyph-ssh`. Glyph then updates together with the rest of the system. The package brings the system libraries the desktop app needs, including `libxkbcommon-x11`, without which it does not start on X11. The package lists are signed. For x86_64; installing, starting and updating was tested in containers of Ubuntu 22.04 and 24.04, Debian 12, Fedora, openSUSE Tumbleweed and Arch Linux.
- **The `.deb`, `.rpm` and pacman packages are part of each release** as single files too.

### Changes
- **A packaged copy leaves updating to the package manager.** The desktop app and `glyph-cli update` show the command to run instead of replacing files the system manages. All other downloads update as before.

## v3.0.8 — A Steady VNC Screen

### Fixes
- **The remote screen no longer flashes while you use it.** Each screen update, including every mouse movement, was shown as one large image that the renderer uploads in the background, drawing nothing until it arrives. The screen is now drawn in bands small enough to be uploaded before drawing, and bands that did not change are not uploaded again.

## v3.0.7 — Start VNC: One-Click Remote Desktop on Linux Servers

### New
- **Start VNC: a remote desktop on a Linux server with one button.** The VNC tab used to need a VNC server that you had set up yourself. **Start VNC** now finds out what the server has (distribution, package manager, installed VNC programs, who is signed in, which desktops run on X11) and offers what fits: share the screen that is there (the login screen or a signed-in X11 desktop) with `x11vnc`, or open a separate desktop with TigerVNC `Xvnc`, with Xfce when the server has no X11 desktop. Before installing anything it shows the exact command it will run as root and waits for your click; when an installed VNC program has an update it shows that command too and asks. The VNC server listens on `127.0.0.1` only, gets a new random password each time and is reached through the SSH connection. **Disconnect** or closing the window stops it, and it stops by itself when no viewer is connected. Works with `apt-get`, `dnf` (with EPEL on RHEL-like systems), `pacman` and `zypper`; on Arch-based systems an install or update is always a full system upgrade (`pacman -Syu`), because a single package installed on an out-of-date system may not start. Tested on Manjaro and, in containers, on Ubuntu 24.04, Debian 12, Fedora 45, AlmaLinux 9, openSUSE Leap 15.6 and Arch Linux. Start VNC is not available to agents through MCP.

## v3.0.6 — Update Checks That Work Past GitHub's Hourly Limit

### Fixes
- **Checking for updates works when GitHub's hourly limit is used up.** GitHub allows 60 API requests an hour per internet connection, shared by everyone on it, and then answers "403 Forbidden". The desktop app and `glyph-cli` now read the newest version and its files from GitHub's release pages in that case. The download is checked against `SHA256SUMS.txt` as before; the release notes are replaced by a link. If the pages do not answer either, the message says when to try again.

## v3.0.5 — Server Sharing, MCP Setup & Linux Compatibility Fixes

### Security
- **Updated `serde_json` (1.0.157) and `p521` (0.14.1)** to the versions that fix RUSTSEC-2026-0649, -0650, -0659 and -0662.

### Fixes
- **The Linux desktop app starts on older systems again.** The 3.0.4 desktop app needed glibc 2.43, so it did not start on Ubuntu 24.04, Debian 13 or Linux Mint 22. Linux files are now built on Ubuntu 24.04 and need glibc 2.35 or newer; the release stops if a file needs more. Built-in ZeroTier needs glibc 2.38.
- **A server shared as a `.glyph` file no longer arrives asking for an SSH key.** If a password server still had an old key attached, the importing computer stopped at the missing key and never tried the password. A server set to **Password (or Auto-Detect)** now signs in with its password first; an attached key is tried after it, and is skipped if it is missing or unreadable. Servers imported by earlier versions work without being edited. Servers that rely on their attached key keep working, and a server that is set to use a key still reports a missing key.
- **Exports carry the login a server really uses:** username, port, password and jump host are filled in from its identity and groups. Previously a password stored in an identity was left out.
- **Imports remove links that lead nowhere** (keys, identities, groups and jump hosts that are not in your vault), connect servers to jump hosts in the same file, and list what each server still needs.
- **The export dialog and `glyph-cli` say what the file contains** before exporting: that it holds passwords, which servers' SSH keys are not included, and which jump hosts were not selected. A private key pasted into a server's key path field is no longer written to the file.
- **The `KEY` badge and the edit form show the sign-in method that is really used.** Choosing **Password** in the host or identity form removes the attached key, and a key that is no longer in the vault is shown as missing instead of as "None".
- **1-click MCP setup, Claude Desktop from the Microsoft Store:** Glyph now uses the app's own copy of `claude_desktop_config.json` when there is one, or when no regular file exists.
- **1-click MCP setup, VS Code:** Glyph now writes to `~/.copilot/mcp-config.json` (or `$COPILOT_HOME`), the user file in the current VS Code documentation, instead of `settings.json`. Its old entry in `settings.json` or `mcp.json` is removed after a backup; until then Settings shows **Old location**.

### Changes in behaviour
- **Password before key:** on a server set to **Password (or Auto-Detect)** that has both a password and a key, the password is now tried first. If the saved password is out of date and the key is what works, choose the key as the sign-in method so that the old password is not sent on every connection.
- **A server set to use a key, with no key and no password saved,** now stops with a message instead of trying the SSH agent. Choose **SSH Agent** for such a server.
- **`glyph-cli connect --key`** now tries that key first and reports an error if it cannot be read.
- **VS Code without the Copilot harness** does not read the new file. Use **Custom / Manual Config Writer** with the `servers` format and `Code/User/mcp.json` there.

## v3.0.4 — Vault Safety, Agent Access Controls & Reliability Fixes

> **Before you update:** update `glyph-desktop`, `glyph-cli` and `glyph-mcp` together, and **update every computer that uses Sync before syncing again**. This version writes a new sync snapshot format and, on computers without a keychain, a new key-file format that Glyph 3.0.3 cannot read: a 3.0.3 device will report a wrong sync password until it is updated (see *Changes in behaviour*). `.glyph` server exports are unchanged and still open in older versions and in Glyph Mobile.

### Security
- **AI agents (MCP) now have an access level.** **Settings → AI Agents (MCP) → Agent access** is `Off`, `Read-only` or `Full` (stored in `~/.glyph/agent_access.json`). New installations start at `Read-only`; installations that already had an MCP client set up for Glyph start at `Full`. Read-only agents can list and read, but cannot run commands, change files, start tunnels or act on containers.
- **Agents can no longer trust a server's host key on their own.** A connection started by an agent to a server whose key Glyph has never seen is refused with the fingerprint and a request to connect once in the app; a changed key is always refused. You can allow first-use trust for agents in Settings.
- **The agent API stops while the App Lock is on.** Every request is answered with "locked" until you unlock.
- **The API token is replaced every time Glyph starts**, and `glyph-mcp` checks that the program on the API port knows the token before sending it. Requests from web pages (an `Origin` header) or with a non-local `Host` are refused, and `glyph-mcp` refuses a `GLYPH_API_URL` that is not on this computer.
- **Agent reverse tunnels are limited to loopback** on both ends unless you allow more in Settings.
- **Updates fail closed.** An update is installed only if its SHA-256 is listed in the release's `SHA256SUMS.txt` and matches, checked after the download and again just before it runs. Previously a missing checksum file meant installing without a check. This is an integrity check; releases are still not signed. `glyph-cli update` stages files in a private, randomly named directory.
- **`install.sh` fails closed too**: no checksum, no install (`--insecure-skip-checksum` exists for the case where no checksum is published). It no longer replaces an unrelated file named `glyph`.
- **WebDAV sync requires `https://`.** Plain `http://` is allowed for `localhost`, or after you tick **Allow an http:// address** in Settings (or set `GLYPH_SYNC_ALLOW_INSECURE_HTTP=1`), because the WebDAV password would otherwise be sent unencrypted.
- **No more second vault key.** If the keychain is unavailable or empty, Glyph no longer creates a new key and splits your vault between two keys; it uses the existing key file or stops with an explanation and changes nothing.
- **Fallback key file:** on computers without a keychain, the key file no longer pretends to be encrypted with a key derived from your user and host name. It is now protected by file permissions only, or by a passphrase if you set `GLYPH_VAULT_PASSPHRASE`. Changing your user or host name no longer locks you out.
- **App Lock:** wrong passcodes are slowed down after 5 attempts (30 seconds, doubling up to 15 minutes, also across restarts), in the desktop app and `glyph-cli`. New passcodes need at least 8 characters. While locked, the tray's server list is disabled, user actions are ignored and typed passwords in open forms are cleared. The App Lock is still a screen, not encryption.
- **Copied secrets** are removed from the clipboard after 30 seconds (if the clipboard still holds them) and are excluded from clipboard history where the OS allows it.
- **Links from the network** (for example a tunnel's URL) are opened only if they are plain `http://` or `https://` addresses.
- **Downloads to a local folder** clean up server-supplied file names (no path separators, `..`, drive letters or Windows device names) and ask before replacing an existing file.
- **Remote (`-R`) tunnels** started from the Tunnels page now ask the server to listen on `127.0.0.1` unless you enter another address.
- **The TUI's background Stats and Docker panes** no longer accept and save unknown host keys. `glyph-cli` refuses unknown and changed keys when it has no terminal to ask on, and `--trust-host` never accepts a changed key without confirmation.
- **The bundled `libzt.dll`** is checked against its recorded SHA-256 at build time, and the copy Glyph extracts at runtime is checked before it is loaded. A `GLYPH_LIBZT_PATH` override must be an absolute path in release builds.
- **Container IDs** that could be read as command options are rejected.
- **Release pipeline:** a release is built only after the full CI passes for that commit; all GitHub Actions are pinned to commit hashes; build jobs have read-only access; the tag is created only after every file and `SHA256SUMS.txt` are verified; published files are never replaced. `cargo-deny` and Dependabot now watch dependencies.

### Fixes
- **A damaged vault file is no longer treated as empty** (and then overwritten). Glyph shows an error, keeps a copy of the damaged file, and offers to restore the last good backup. Every save is atomic and keeps the previous file as `glyph_vault_v3.json.bak`. A vault written by a newer Glyph is refused instead of being overwritten.
- **The desktop app and `glyph-cli` no longer overwrite each other's changes** to the vault, and the desktop app picks up CLI changes within a few seconds.
- **Sync now carries edits and deletions** (newest change wins per record) and includes per-server secrets. Previously it only added items that were missing, so edits never arrived and deleted items came back. Known host keys and per-server command snippets are still not synced.
- **Connecting:** closing the Connecting dialog now cancels the attempt, and opening a server that is already connecting or connected no longer starts a second session. The connection timeout no longer runs while you read a host-key prompt.
- **One-time codes and other keyboard-interactive prompts** are shown to you (dialog in the desktop app, prompt in `glyph-cli`) instead of being answered with your password.
- **Classic PEM private keys** (PKCS#1, PKCS#8, SEC1, such as AWS `.pem` files) and PuTTY `.ppk` keys can be used and imported.
- **Disconnects:** a server window now stays open when the connection drops, keeps your terminal and unsaved editor text, and offers **Reconnect**. Tunnels release their local ports when a connection drops.
- **Unsaved remote-file edits** are no longer lost when you go back, close the window, quit, install an update, or an agent acts on the same server: Glyph asks to save, discard or cancel. **Ctrl+S** saves.
- **A failed or cancelled upload, save or download no longer destroys the file it was replacing**; the new file is written beside it and swapped in when complete.
- **Remote commands can no longer hang forever:** commands have a time limit and an output limit, and copy, delete and container actions now report failure when the remote command fails instead of searching the output for "error".
- **Terminal:** search no longer crashes in a session without scrollback; programs that query the terminal (cursor position, device attributes, colours) now get answers; bracketed paste and mouse reporting work in `vim`, `tmux`, `htop` and similar; the mouse wheel scrolls full-screen programs; double- and triple-click select a word or line; combining characters and dim text are drawn; highlights stay aligned after wide characters.
- **Session recordings** no longer corrupt characters split across chunks, record the real terminal size and resizes, and never overwrite an existing file.
- **VNC:** Ctrl+letter keys work, the mouse wheel no longer sticks, resizing the remote desktop no longer breaks the connection, server-supplied sizes are checked, the handshake has a 20-second limit, Hextile and ZRLE encodings are supported, and updates are requested only as fast as they are drawn.
- **`glyph-cli exec`** exits with the remote command's exit status and writes remote stderr to stderr.
- **TUI:** the App Lock passcode is asked once, before the full-screen interface starts, instead of inside it and repeatedly.
- **Dashboard:** CPU no longer shows the logged-in user count on some hosts; disk usage shows the `/` filesystem instead of the first row of `df`; the statistics work when your login shell is not bash-like; the dashboard shows a waiting or "unavailable" state instead of 0 %; the "shared hosting" banner is gone.
- **Hosts and groups:** choosing an identity no longer connects as `root` because the form pre-filled it; a group's default port now applies to its hosts; the tag filter matches tags inherited from groups; deleting a server that others use as a jump host warns you and clears those references.
- **Importers:** PuTTY `.reg` files exported by `regedit` (UTF-16) are read; CSV handles quoted fields and a byte-order mark; OpenSSH config import follows `Include`, applies wildcard `Host` defaults, ignores `Match` blocks it cannot evaluate, uses the first value like OpenSSH, links `ProxyJump` hosts, and uses your local user name instead of `root`; SSH config export quotes values; DigitalOcean and Hetzner imports fetch every page.
- **`.glyph` import** accepts files whose entries carry both `privateKey` and `privateKeyPath`.
- **1-click MCP setup** no longer replaces a client configuration file it cannot parse. It edits only Glyph's entry, keeps comments, and saves a backup first.
- **Updates:** pre-release versions are ordered correctly (`rc.10` after `rc.9`); if an update fails to apply after Glyph has quit, the old version is started again and the next launch says what went wrong.
- **ZeroTier:** a first start that timed out can be retried without restarting Glyph; sockets are no longer leaked when a connection is cancelled; storage-migration problems are reported.
- **Errors from the vault are shown** instead of the UI reporting success; destructive actions (deleting keys, identities, groups, secrets, snippets, tunnel profiles, known hosts, turning off the App Lock, `compose down`) now ask first.
- **Startup problems are shown in a dialog** on Windows instead of failing silently, and starting Glyph a second time brings the running window forward.
- **Slow work** (key generation, export and import encryption, passcode hashing, local folder listing) no longer freezes the window.
- **Activity log** is written in the background and rotated at 2 MiB (`activity.log.1`).

### Changes in behaviour
- **Agent connections to servers you have never opened in Glyph now fail** with `host_key_unknown` until you connect once in the app or allow first-use trust in **Settings → AI Agents (MCP)**.
- **Agents on a new installation are read-only** until you choose `Full`. Running commands, writing files, tunnels and container actions are refused with `read_only` at that level.
- **`glyph_sftp_delete` no longer deletes a non-empty directory** unless `recursive: true` is passed, and refuses `/`, `.`, paths that climb with `..` and recursive deletion of top-level directories.
- **`glyph_execute_command`** has a time limit (default 120 s, up to 1800 s with `timeoutSeconds`) and a 1 MiB output limit, and returns `stdout`, `stderr`, `exitCode` and `timedOut` alongside `output`. Cancelling the call in your MCP client stops the remote command.
- **Agent-opened server windows are now shown** on screen (not forced to the front) instead of running hidden.
- **Tools that cache the API token** must re-read `~/.glyph/mcp_token` after each Glyph start. A new `glyph-mcp` needs a desktop app of the same version.
- **Updates without a matching `SHA256SUMS.txt` entry are refused** instead of installed unchecked.
- **WebDAV sync over `http://`** to anything other than `localhost` stops with an error until you allow it in Settings.
- **Sync snapshots are written in a new format** that Glyph 3.0.3 cannot read (it reports a wrong password); this version still reads old snapshots. A new sync location needs a passphrase of at least 8 characters.
- **Key file (computers without a keychain):** an existing `.vault_key.bin` is converted to a new format the first time it is used, and the original is kept as `.vault_key.bin.v1.bak`. Glyph 3.0.3 cannot read the converted file.
- **Remote (`-R`) tunnels saved by earlier versions** now listen on the server's `127.0.0.1` instead of `0.0.0.0`. To expose one publicly again, enter `0.0.0.0` in **Server listens on** and save the rule.
- **Terminal shortcuts:** **Ctrl+C** copies only while text is selected and otherwise interrupts; a plain right-click copies and no longer pastes (use **Shift+Right-click**, **Shift+Insert** or **Ctrl+Shift+V**); in full-screen programs plain **Ctrl+V** and **Ctrl+F** go to the program. A multi-line paste into a program without bracketed paste, or any multi-line paste while Broadcast is on, asks first. Broadcast is now a list with an on-screen banner.
- **The UDP option on the Tunnels page is gone**; it never did anything, and tunnels are TCP.
- **New App Lock passcodes need at least 8 characters** (existing shorter passcodes still work). The setting is now called **App Lock** throughout the app and `glyph-cli`.
- **New settings in Settings → Interface & Mode:** turn off the startup update check and the download of operating-system icons (stored in `desktop_prefs.json`).
- **New environment variables:** `GLYPH_VAULT_PASSPHRASE` (protects the fallback key file), `GLYPH_VAULT_ALLOW_NEW_KEY=1` (start over with a new key when the old one is lost), `GLYPH_SYNC_ALLOW_INSECURE_HTTP=1`.
- **Host form:** Username and Port may be left empty to take them from the identity or group. Hosts imported from an OpenSSH config without a `User` get your local login name instead of `root`.
- **SFTP:** at most three transfers run at once per window; the rest wait in the queue. Transfers in progress appear on the server as hidden `.<name>.glyph-part-<id>` files.
- **Windows installer:** no longer force-closes every `Glyph.exe`, `glyph-cli.exe` and `glyph-mcp.exe` on the computer, and no longer deletes every `*.dll`, `*.pak`, `*.dat` and `*.bin` file (or the whole `resources` folder) in the folder you choose. The files of Glyph v2 are removed by name, and only when that folder holds a Glyph v2 install. A silent install does not close a running Glyph; an interactive one tells you what will be disconnected and lets you cancel.
- **TUI:** stopping or restarting a container asks you to press `y`.
- **`glyph-cli connect`** exits with an error when the connection drops.
- **CI check names changed** ("Security Guard" is now "Known-indicator tripwire"; new rustfmt, cargo-deny, script and installer jobs).

### Not changed yet
- The App Lock does not encrypt the vault; the vault key is not derived from the passcode.
- Host names, user names, environment variables and port-knocking sequences in the vault file are not encrypted.
- `.glyph` exports still contain server entries only and are not a full backup.
- Releases are not code-signed and the checksum file is not signed.
- Terminal output from quick terminals (local shell, serial, Telnet) and VNC still has no backpressure.
- After **Continue with a new key** (vault key lost), passwords and keys saved under the old key stay unreadable in the vault; Sync and `.glyph` export stop with an error until those entries are re-entered or deleted.

---

## v3.0.3 — Desktop GUI + Optional Terminal CLI / Interactive TUI (`glyph-cli`) & Linux Terminal Installer

> **Desktop GUI remains the default experience** (`Glyph.exe` / `Glyph.app` / `glyph-desktop`), now paired with a standalone **Terminal CLI & TUI (`glyph-cli`)** so you can freely use the GUI, the Terminal TUI, or both side-by-side!
>
> **Linux / macOS Terminal One-Liner** (`--cli` headless default, or `--desktop` / `--appimage` for full GUI + MCP + CLI):
> ```bash
> curl -fsSL https://raw.githubusercontent.com/TheLunatic1/Glyph/main/scripts/install.sh | bash
> ```

### What's New
- **Seamless Freedom Between Desktop GUI & Terminal TUI:**
  - **Desktop GUI (`Glyph.exe` / `Glyph.app` / `glyph-desktop`)** opens by default as always, with a new **Terminal UI (TUI)** button in the Quick Launch sidebar, a Command Palette (`Ctrl+K`) launcher, and a **Settings → Interface & Mode** toggle if you ever want to switch your default launch mode between **Desktop GUI** and **Terminal TUI**.
  - **Windows Start Menu & Installer (`Glyph-Setup-3.0.3.exe`)** installs both **Glyph** (Desktop GUI) and **Glyph Terminal (TUI)** (`glyph-cli.exe`), plus standalone `Glyph-v3.0.3-windows-x64-cli.exe` on GitHub Releases.
  - Inside the Terminal TUI, press **`g`** anytime (or run `glyph-cli gui`) to launch the Desktop GUI immediately.
- **Standalone Headless Terminal CLI & Interactive TUI (`glyph-cli`, plus `glyph` link on Linux/macOS):**
  - Zero X11/Wayland/GTK dependencies — runs cleanly even on headless Linux servers over SSH, sharing your encrypted Glyph Vault and built-in **clientless ZeroTier (`libzt`)** engine:
    - `glyph-cli ls`, `glyph-cli add`, `glyph-cli rm`, `glyph-cli connect <target>`, `glyph-cli exec <target> -- <cmd>`
    - `glyph-cli stats <target> [-w]`, `glyph-cli sftp <target> ls|get|put|cat|mkdir|rm`
    - `glyph-cli tunnel <target> -L/-R/-D`, `glyph-cli docker <target> ps|start|stop|restart|logs|inspect|compose`
    - `glyph-cli import ssh-config|vault`, `glyph-cli export`, `glyph-cli keys`, `glyph-cli known-hosts`, `glyph-cli zerotier`, `glyph-cli mcp status|install`
- **Terminal-Native Lifecycle (`scripts/install.sh` + `glyph-cli update`):**
  - `glyph-cli update [--check]` compares the download's **SHA-256** with the release's `SHA256SUMS.txt` (an integrity check, not a signature) and replaces `glyph-cli` (plus any installed Desktop/MCP binaries) in place.
  - `glyph-cli desktop install [--appimage]`, `glyph-cli gui`, `glyph-cli mode [gui|tui]`, and `glyph-cli uninstall [--desktop|--all]` let you manage everything from either interface.

---

## v3.0.2 — Built-in ZeroTier Virtual Network Node (`libzt`)

> **Upgrading from `v3.0.1`?** Click **View Release Notes & Update -> Download & Install -> Restart & Install** right inside Glyph! (If you are still on Windows `v3.0.0`, install [`Glyph-Setup-3.0.2.exe`](https://github.com/TheLunatic1/Glyph/releases/download/v3.0.2/Glyph-Setup-3.0.2.exe) once directly.)

### What's New & Fixed
- **Built-in, Clientless ZeroTier Support (`libzt`):**
  - Uses ZeroTier's C++ `libzt` library, embedded in the binaries (a prebuilt DLL on Windows, built from source in the release workflow for macOS and Linux; see `assets/libzt/PROVENANCE.md`).
  - Restores embedded ZeroTier virtual networking across **Windows (`x64`)**, **macOS Universal (`arm64` + `x64`)**, and **Linux (`x64`)** — connect directly to private ZeroTier hosts (e.g. `10.x.x.x`) with **zero** OS-level ZeroTier One installation and **zero** admin/TUN/TAP driver privileges required.
  - Replaces the temporary `v3.0.0`/`v3.0.1` system-routing fallback across SSH, SFTP, Tunnels, Docker/Compose, VNC-over-SSH, Port Knocking, Bastion/`ProxyJump` hops, and `glyph-mcp` (`glyph_connect_server`).
- **Seamless Glyph v2 Identity & Authorization Migration:**
  - Automatically migrates existing Glyph v2 `zt_node` identities, network memberships (`networks.d`), and peer caches (`peers.d`) into Glyph v3 on first connect so already-authorized nodes connect immediately without re-authorizing in ZeroTier Central.
- **Live ZeroTier Diagnostics & Node ID Visibility:**
  - Displays your built-in 10-character ZeroTier Node ID right in the Server Configuration form and live connection status feed, with actionable authorization prompts if a private network marks the node `ACCESS_DENIED`.

---

## v3.0.1 — Window Lifecycle & Resizing, Live Activity Logger, Focus-Safe MCP & Updater Fix

> **Upgrading from Windows `v3.0.0`?** Because `v3.0.0` contained a Windows self-updater launcher bug (`0x0800_0008`), install [`Glyph-Setup-3.0.1.exe`](https://github.com/TheLunatic1/Glyph/releases/download/v3.0.1/Glyph-Setup-3.0.1.exe) once directly. Starting from `v3.0.1`, one-click in-app **Restart & Install** updates work automatically end-to-end.

### What's New & Fixed
- **Independent Manager Window Close:** Closing the Glyph Manager window while child Server or Quick Terminal windows are open now cleanly closes only the Manager window without interrupting active child sessions (and reopens easily from the system tray or when no windows/tray remain).
- **Full 8-Direction Window Resizing & Cross-Platform Titlebars:**
  - Frameless Manager, Server, and Quick Terminal windows on Windows & Linux now support full edge and corner drag resizing (`N`, `S`, `E`, `W`, `NE`, `NW`, `SE`, `SW`) with resize cursors plus double-click titlebar maximize.
  - macOS builds now use transparent full-size content titlebars with proper traffic-light spacing so native macOS resizing and snapping work natively.
- **In-App Activity Logger (`Logs` button / `Ctrl+Shift+L`):**
  - Live chronological feed of **Success**, **Info**, **Warning**, and **Error** events across SSH, SFTP, Tunnels, Docker/Compose, VNC, Vault, Updater, and MCP tool calls.
  - Filter by severity or keyword, copy formatted logs to clipboard, view unread warning/error counts right in the titlebar, and persist sanitized events to `~/.glyph/activity.log`.
- **Zero Focus Stealing for AI / MCP Work:**
  - `glyph-mcp` background operations (and MCP auto-launch) no longer pop Glyph windows on top of your browser, video player, or active app.
  - Background MCP server sessions appear under **Active Sessions** in Manager and in the `Ctrl+K` Command Palette so you can click to focus them on demand.
- **Fixed Windows In-App Auto-Updater & NSIS Upgrade Swap:**
  - Launches downloaded `Glyph-Setup-*.exe` installers directly with `CREATE_NEW_PROCESS_GROUP` (`0x0000_0200`) instead of passing mutually exclusive Win32 creation flags (`CREATE_NO_WINDOW | DETACHED_PROCESS`) to `powershell.exe`, and uses valid `CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP` (`0x0800_0200`) with `~/.glyph/updater.log` fallback logging for standalone/zip updates.
  - Cleanly closes any running `Glyph.exe` during both interactive and silent upgrades and rotates locked `glyph-mcp.exe` handles via `glyph-mcp.exe.old.$HWNDPARENT`.

---

## v3.0.0 — Rust Rewrite, Native Auto-Updater & 36-Tool Visual MCP

> **Upgrading from Glyph v2 (Electron)?** Glyph **v3.0.0** is a rewrite in Rust with no Node.js or Chromium runtime: a UI drawn by `iced` (GPU-rendered through `wgpu` where a compatible adapter is available), `.glyph` server export/import, and an interactive **in-app updater**. Click **Download & Install** in your update prompt or install [`Glyph-Setup-3.0.0.exe`](https://github.com/TheLunatic1/Glyph/releases/tag/v3.0.0) directly.
>
> *Wording corrected after release: these notes originally described v3.0.0 as written entirely in Rust, called its MCP tools audited and its sync zero-knowledge, and compared it with another product. None of those statements was supported; see the README for what is and is not Rust and [`SECURITY.md`](SECURITY.md) for the security posture.*

### Highlights
- **Rust Desktop & Engine:** Rebuilt from the ground up with `iced`, `alacritty_terminal`, `russh` (`ring`), and `axum` — no Node.js, no Chromium and no OpenSSL across Windows, macOS Universal (`arm64` + `x64`), and Linux. (`ring` itself contains C and assembly.)
- **Native In-App Auto-Updater + v2 Upgrade Bridge:**
  - Silent startup release check + manual check under **Settings -> Updates**, live top notification banner, formatted release notes dialog, streaming progress bar (`%` and speed), and a **SHA-256** integrity check of the download against the release's `SHA256SUMS.txt`.
  - One-click **Restart & Install** across Windows (NSIS `Glyph-Setup`, standalone `.exe`, `.zip` bundle), Linux (`.AppImage` and `.tar.gz`), and macOS (Universal `.app` `.zip` and `.dmg`).
  - Publishes `latest.yml`, `latest-mac.yml`, and `latest-linux.yml` manifests so legacy Electron v2.7.6 users automatically receive update notifications and can upgrade directly to Rust v3.0.0.
  - **macOS Universal Gatekeeper note:** Ad-hoc signed without paid Apple notarization — drag `Glyph.app` to `/Applications`, then open via **System Settings -> Privacy & Security -> Open Anyway** or `xattr -cr /Applications/Glyph.app`.
- **v2 Look and Feel, Terminal & Connectivity:**
  - Bundled **IBM Plex Sans/Mono** typography, **Lucide** icon font, crisp frameless window controls, animated splash screen, and automatic distro OS icons (including Oracle Linux `ol`).
  - Split terminal panes, Broadcast Input (`Window Tabs` / `All Windows`), regex keyword highlighting, and asciinema v2 `.cast` + `.log` session recording.
  - Local Shell (`pwsh` / `bash` / `zsh`), Serial/UART, Telnet, Remote forwarding (`-R`), Dynamic SOCKS5 proxies (`-D`), SSH Agent Forwarding (`-A`), and TCP/UDP Port Knocking.
  - Nested Host Groups with cascading inheritance, reusable Credentials & Identities, Snippet Packages with `{{var}}` templates, multi-host group execution, and OpenSSH/PuTTY/CSV/DigitalOcean/Hetzner/Tailscale importers.
  - Dual-pane SFTP (`Remote <-> Local` and direct `Remote <-> Peer Server` streaming) with cancellable transfer queue, Docker/Podman + Compose manager, RFB 3.8 VNC-over-SSH viewer, Master Passcode lock, and encrypted vault-snapshot sync to a folder or WebDAV.
- **36 MCP Tools with Live UI Visualization:**
  - Native standalone `glyph-mcp` binary with non-blocking Windows auto-launch of `glyph-desktop` onto your active desktop.
  - Live `AI Agent` terminal tab, live SFTP editor & directory refreshes, Dashboard telemetry sync, Tunnel direction switching, Container Logs/Inspect sub-tabs & Compose output, Group broadcast execution, and VNC tab control — while deliberately excluding secret decryption, private key export, destructive host deletion, and root filesystem deletion.

*(The previous Electron/React v2.7.6 codebase remains archived on the [`legacy-electron`](https://github.com/TheLunatic1/Glyph/tree/legacy-electron) branch.)*
