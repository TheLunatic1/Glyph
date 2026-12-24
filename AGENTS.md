# AGENTS.md — Glyph v3 Developer & Architecture Guide

## Project Overview
**Glyph v3** is a cross-platform (Windows, macOS, Linux) desktop SSH client written in Rust: terminal, server telemetry, dual-pane SFTP browser/editor, Docker/Podman manager, VNC-over-SSH viewer, encrypted credential vault, a terminal CLI/TUI, and a 36-tool Model Context Protocol (MCP) server. The previous v2 codebase is archived on branch `legacy-electron`. Glyph Mobile is a separate repository and is not covered by this file.

The application code is Rust. It is not "100% Rust": the optional built-in ZeroTier support loads the C++ `libzt` library, and the `ring` crypto crate contains C and assembly. Do not describe the project as pure Rust in docs, UI strings or commit messages.

## Workspace Layout
```
Glyph/
├── .github/
│   ├── workflows/
│   │   ├── ci.yml            # rustfmt, cargo-deny, script tests + libzt.dll hash, NSIS compile; Win/Mac/Linux: banned-crate check, clippy -D warnings, cargo test. Reusable (workflow_call) as the release gate
│   │   ├── release.yml       # prepare -> CI gate -> build (read-only) -> publish: verify files + SHA256SUMS.txt, draft release, create tag v<version>, publish
│   │   ├── linux-repo.yml    # After a release: signs the apt, dnf/zypper and pacman repositories and puts them on GitHub Pages
│   │   └── security-guard.yml # "Known-indicator tripwire": greps for one known JavaScript dropper (see SECURITY.md). Not a malware scanner
│   ├── dependabot.yml        # Cargo and GitHub Actions update PRs
│   └── ISSUE_TEMPLATE/, PULL_REQUEST_TEMPLATE.md
├── assets/
│   ├── fonts/                # Bundled IBM Plex Sans/Mono static TTFs (SIL OFL 1.1)
│   ├── libzt/                # LICENSE-LIBZT.txt, PROVENANCE.md, win-x64/libzt.dll (prebuilt, hash-checked, embedded on Windows)
│   └── logo.png, logo.ico    # Application & tray icons
├── docs/
│   └── MCP.md                # 36-tool MCP & loopback HTTP API reference, access levels, limits, error codes
├── scripts/
│   ├── install.sh            # Linux/macOS installer (fails closed on checksums)
│   ├── installer.nsi         # NSIS Windows installer
│   ├── gen_update_metadata.py # latest*.yml manifests and the per-version release body
│   ├── build_linux_repo.sh   # Signed package repositories from the glyph-ssh packages (run by linux-repo.yml)
│   ├── check_linux_glibc.py  # Fails the release if a Linux file needs a newer glibc than LINUX_GLIBC in release.yml
│   ├── legacy-mcp-shim.cjs   # Bridge for MCP configs written by Glyph v2
│   └── tests/                # test_install.sh, test_gen_update_metadata.py, test_check_linux_glibc.py (run by ci.yml)
├── packaging/                # linux/: glyph-ssh .deb, .rpm and pacman package (nfpm), signing key guide; aur/: AUR package, copied by hand
├── website/                  # Marketing page: static HTML/CSS/JS in public/, no build step (see website/README.md). public/linux is the script that adds the package repository
├── render.yaml               # Render static-site settings and security headers for website/public
├── deny.toml                 # cargo-deny: advisories, licence allow-list, banned crates, crates.io only
├── SECURITY.md               # Reporting, threat model, past-incident advisory
├── THIRD-PARTY-NOTICES.md    # libzt, fonts, icons
└── crates/
    ├── glyph-core/           # Core library + unit tests + loopback SSH E2E test (tests/ssh_e2e.rs, mock server with failure cases) + .glyph sharing between two vaults (tests/glyph_share.rs)
    │   ├── build.rs          # Chooses which libzt binary (if any) to embed and checks its SHA-256
    │   └── src/
    │       ├── models.rs     # Serde data model (servers, groups, identities, sync settings, app lock, ...)
    │       ├── vault.rs      # VaultManager: load/save (atomic, .bak, cross-process lock, schema_version), servers, groups, identities, keys, secrets, snippets, known hosts, app lock, .glyph export/import, sync snapshot + merge
    │       ├── crypto.rs     # AES-256-GCM, Argon2id, scrypt, OS keychain / key file, .glyph container, GLYPHSYNC2 sync container, atomic restricted writes
    │       ├── ssh.rs        # russh (ring) sessions, ProxyJump, host-key and keyboard-interactive prompts, exec with timeout/output cap/exit status, key decoding, port knocking
    │       ├── sftp.rs       # russh-sftp operations; overwrites via hidden .glyph-part- temp files; remote-to-remote transfers streamed through a memory buffer
    │       ├── tunnels.rs    # Local (-L), Remote (-R), and RFC 1928 Dynamic SOCKS5 (-D) tunnels; torn down when the session ends
    │       ├── containers.rs # Docker/Podman & Compose CLI orchestration + parsers
    │       ├── telemetry.rs  # Linux server metrics script (POSIX sh) + parser (CPU/RAM/Disk/Net/Temp/GPU)
    │       ├── local_pty.rs  # Local shell PTY launcher (`portable-pty`)
    │       ├── serial.rs     # Serial/UART session (`serialport`, default-features = false)
    │       ├── telnet.rs     # RFC 854 Telnet + IAC NAWS session
    │       ├── importers.rs  # OpenSSH config (Include, Match, ProxyJump), PuTTY .reg (UTF-16), CSV importers & SSH config exporter
    │       ├── cloud_import.rs # DigitalOcean, Hetzner, Tailscale host importers (paged)
    │       ├── sync.rs       # Encrypted vault snapshot sync to a folder or WebDAV (https only unless opted in)
    │       ├── vnc_setup.rs  # Start VNC: Linux server probe, install/update plan (apt, dnf, pacman, zypper), x11vnc/Xvnc start and stop scripts
    │       ├── agent_access.rs # Agent access settings (off / read-only / full, host-key and tunnel opt-ins) in ~/.glyph/agent_access.json
    │       ├── zerotier.rs   # libloading FFI bindings to libzt, embedded-library loader (hash-checked), socket bridge
    │       ├── mcp_config.rs # MCP client config detector/writer (JSONC-aware, backup, refuses unparseable files)
    │       ├── ui_prefs.rs   # GUI/TUI launch-mode preference and install-location helpers
    │       └── updater.rs    # GitHub Releases check, download, mandatory checksum check, apply helpers, failure note
    ├── glyph-terminal/       # alacritty_terminal emulator (query replies, bracketed paste), mouse reporting (mouse.rs), regex highlights, asciinema .cast recorder, Iced canvas widget
    ├── glyph-vnc/            # RFB 3.8 client (None/VNC auth; Raw, CopyRect, Zlib, ZRLE, Hextile), keysym map, Iced viewport widget + E2E test
    ├── glyph-api/            # Axum loopback REST API (127.0.0.1:15354): token + handshake, access levels, app-lock 423, limits; ApiUiEvent bus + E2E test
    ├── glyph-mcp/            # Standalone stdio JSON-RPC 2.0 MCP binary (concurrent tool calls, cancellation, starts the GUI if needed) + E2E test
    ├── glyph-cli/            # `glyph-cli`: CLI (main.rs, ssh_client.rs, vault_ops.rs), Ratatui TUI (tui.rs), self-update (self_update.rs); no GUI toolkit linked
    └── glyph-desktop/        # Multi-window Iced 0.14 GUI
        └── src/
            ├── main.rs       # Startup, vault-open error dialogs (restore backup / new key), second-launch hand-off
            ├── app.rs        # GlyphApp state, Message enum, event bus, update() and a thin update_inner() dispatcher
            ├── app/          # One `impl GlyphApp` per area: boot, connect, lock, windows, view, terminal, sftp, tunnels, containers, vnc, modals, ...
            ├── lock_and_settings_handlers.rs, palette_and_quick_terminal_handlers.rs,
            │   host_and_snippet_handlers.rs, sftp_and_tunnel_handlers.rs   # Secondary handlers grouped by feature
            ├── tray.rs, theme.rs
            └── ui/           # Views: manager, modals, host_modals, pages (terminal, sftp, tunnels, containers, secrets, commands, vnc, dashboard), confirm, focus, hint, inherit, ...
```

## Architectural Rules & Invariants
1. **No OpenSSL, no `aws-lc`, no CMake/NASM/libudev crates:** `ci.yml` fails if the dependency tree contains `openssl`, `openssl-sys`, `openssl-src`, `aws-lc-rs`, `aws-lc-sys`, `aws-lc-fips-sys`, `cmake`, `nasm-rs`, `libudev` or `libudev-sys`, and `deny.toml` bans the same crates for every release target. Use `ring` + `rustls` (`rustls-tls-webpki-roots-no-provider`) and the RustCrypto crates (`aes-gcm`, `argon2`, `scrypt`, `des`). A plain `cargo build` must keep working with only a Rust toolchain, a C compiler and the Linux packages listed in the README. New dependencies must pass `cargo deny check` (licences, advisories, crates.io only).
2. **`libzt` is the one bundled native library:** It is loaded at runtime through `libloading` in `zerotier.rs`, only when a ZeroTier feature is used. Do not add other prebuilt native binaries to the repository. The committed `libzt.dll`'s SHA-256 is recorded in `crates/glyph-core/build.rs`, `.github/workflows/ci.yml`, `.github/workflows/release.yml` and `assets/libzt/PROVENANCE.md`; change all four, and `THIRD-PARTY-NOTICES.md`, in the same change.
3. **Single-Instance & Loopback REST API:** `glyph-desktop` holds a single-instance lock (`com.glyph.app.v3`; a second launch writes `show-request` in the data folder and exits) and binds Axum HTTP on `127.0.0.1:15354` (`GLYPH_API_PORT` overrides the port for isolated tests). The bearer token is rewritten on every start (`start_local_api_with_rotated_token`), compared in constant time and stored in `~/.glyph/mcp_token` (`GLYPH_MCP_TOKEN_FILE` overrides the path in tests); `glyph-mcp` only sends it after `GET /api/handshake` proves the listener knows it. Never bind the API to a non-loopback address, and keep `glyph-mcp` and `glyph-desktop` in step (they ship together).
4. **Agent access is enforced in `glyph-api`:** Every route except the unauthenticated `GET /api/handshake` is listed in `READ_ROUTES` or `WRITE_ROUTES`; a new route must be added to one of them (write if it runs a command, changes anything, or opens a network path). The app lock answers `423` on every route except `GET /api/handshake`, which reveals only a proof that the listener knows the token. API-initiated SSH connections use `ApiAccessControl::host_key_policy()` (strict unless the user opted in; a changed key is always refused). Do not add a route that bypasses these checks.
5. **Windows Auto-Launch Pipe Hygiene (`glyph-mcp`):** When `glyph-mcp` spawns the desktop app on Windows, it clears `HANDLE_FLAG_INHERIT` on stdio handles (`disable_stdio_handle_inheritance`) and passes `DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP` (`0x0000_0208`). Never pass `CREATE_BREAKAWAY_FROM_JOB` (fails under restricted Job Objects) and never skip clearing pipe inheritance (otherwise MCP clients block on EOF).
6. **MCP UI Events & Security Boundary:** Mutating or visual `glyph_*` routes emit typed `ApiUiEvent` events handled in `GlyphApp::handle_api_ui_event` (`app/api_events.rs`) so the UI shows what an agent did; agent-opened server windows are shown, not hidden. Never expose decrypted secrets, private SSH keys, passwords, vault edits that delete or rewrite saved hosts, the access settings, or local filesystem access through the API or MCP. `docs/MCP.md` is the reference for the boundary; change the code, its tests and that document together.
7. **Host keys are never trusted silently:** The desktop app and `glyph-cli` ask (`HostKeyPrompt`); background connections that cannot ask (TUI panes, scripts without a terminal) refuse. Only an explicit opt-in (`--trust-host`, `autoTrustNewHostKeys`) accepts a never-seen key, and nothing accepts a changed key without a person confirming it.
8. **The app lock is a UI gate, not encryption:** Interactive unlock paths must call `VaultManager::try_unlock_app_lock` (throttled), not `verify_app_lock_passcode`. User-origin messages are dropped while locked (`app/lock.rs`). Do not describe the lock as protecting the vault file.
9. **macOS Cross-Arch Compatibility:** `release.yml` builds universal macOS binaries (`aarch64-apple-darwin` + `x86_64-apple-darwin` via `lipo`) — avoid target-only crates or inline assembly that breaks on either target.
10. **On-disk formats are user data:** The vault file (`glyph_vault_v3.json`, with `schema_version` = `VAULT_SCHEMA_VERSION`), the key file (`.vault_key.bin`, `glyph-key-v2:` text format; the 3.0.3 binary format is still read), the `.glyph` container (`base64(salt || iv || tag || ciphertext)`, scrypt + AES-256-GCM, servers only) and the sync snapshot (`GLYPHSYNC2:` container; headerless 3.0.3 snapshots are still read) are read by released versions and, for `.glyph` server exports, by Glyph Mobile. Any change must keep reading the old format and come with a test. A field that older versions would misread needs a `VAULT_SCHEMA_VERSION` bump. The vault must never be opened as empty or overwritten after a read error, and every write goes through `begin_write()` (lock + reload) and `write_restricted_file` (atomic).
11. **Exhaustive message handling in the desktop app:** `handle_modal_msg`, `handle_sftp_msg`, `handle_commands_msg` and `handle_tunnels_msg` have no catch-all arm. A new variant needs its own arm, or must be added to the routed `msg @ (...)` group that forwards to the secondary handler (Settings-dialog variants: top of `app/modals.rs`).
12. **Claims must be checkable:** Do not add words such as "audited", "100%", "zero-knowledge" or comparisons with or names of other products to docs, release notes, UI text or identifiers unless the repository contains the evidence. Deferred work must not be described as done.

## Build, Test & Verify Workflow
```bash
# Format (CI runs `cargo fmt --all -- --check`)
cargo fmt --all

# Lint (zero warnings allowed; CI runs this)
cargo clippy --workspace --all-targets -- -D warnings

# Run all unit & loopback E2E suites (SSH, SFTP, VNC, REST API, MCP stdio)
cargo test --workspace

# Dependency policy (CI runs this with deny.toml)
cargo deny check

# Script tests (CI runs these)
bash scripts/tests/test_install.sh
python3 -B -m unittest discover -s scripts/tests -p "test_*.py"

# Run desktop GUI from source
cargo run -p glyph-desktop

# Build release binaries
cargo build --workspace --release
```

Do not change the `version` in `Cargo.toml` unless you intend to publish: a version change on `main` triggers `release.yml`. Before that, rename the `## Unreleased` heading in `RELEASE_NOTES.md` to `## v<version> — <title>`: the release text is taken from the `## v<version>` section, and only `###` subheadings may be used inside it.

### Windows Low-Memory Cargo Guardrail
On Windows hosts with tight memory when compiling debug artifacts alongside the browser/IDE:
```powershell
$env:CARGO_PROFILE_DEV_DEBUG="0"
cargo clippy --workspace --all-targets -j 1 -- -D warnings
cargo test --workspace -j 1
cargo build --workspace --release -j 2
```
