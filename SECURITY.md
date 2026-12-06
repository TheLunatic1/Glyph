# Security Policy

Glyph stores SSH credentials and can run commands on your servers, so security reports are taken seriously. Glyph has **not** had an independent security audit.

## Supported versions

| Version | Supported |
|---|---|
| Latest `3.x` release on [`main`](https://github.com/TheLunatic1/Glyph/releases/latest) | Yes. Fixes ship in a new release; older `3.x` releases are not patched separately. |
| `2.x` (Electron, branch [`legacy-electron`](https://github.com/TheLunatic1/Glyph/tree/legacy-electron)) | No. Archived, no fixes. |

## Reporting a vulnerability

Please report privately, not in a public issue:

1. If GitHub's private vulnerability reporting is enabled for the repository, open the **Security** tab and choose **Report a vulnerability**, or go straight to <https://github.com/TheLunatic1/Glyph/security/advisories/new>. Only the maintainer sees a report sent this way.
2. If that form is not available, open a public issue that says only that you have a security report and want a private channel. Do not put details in the issue.

A useful report says which version and operating system you used, what you did, what happened, and what an attacker gains. A proof of concept helps but is not required.

There is no bug bounty and no guaranteed response time.

## Scope

In scope:

- The code in this repository: the desktop app (`glyph-desktop`), the terminal CLI/TUI (`glyph-cli`), the MCP server (`glyph-mcp`), the loopback HTTP API (`glyph-api`) and the shared crates.
- The vault file format, the `.glyph` export format and the sync snapshot.
- The installer and update path: `scripts/install.sh`, `scripts/installer.nsi`, the in-app updater and the GitHub Actions workflows that build releases.

Out of scope here:

- Glyph Mobile, which has its own repository: <https://github.com/TheLunatic1/glyph-app>.
- Vulnerabilities in the servers you connect to.
- Bugs in third-party components (see [`THIRD-PARTY-NOTICES.md`](THIRD-PARTY-NOTICES.md)). Report those upstream, but do tell us if the way Glyph bundles or uses a component makes it exploitable.

## Threat model

What Glyph is designed to do:

- Keep saved passwords, passphrases, SSH private keys stored in the Vault key store, secret values and the WebDAV password encrypted in the vault file with AES-256-GCM. The encryption key is random and is kept in the operating system keychain; where no keychain is available it is kept in a key file in Glyph's data directory, protected by file permissions (owner-only on Unix systems) or, if you set `GLYPH_VAULT_PASSPHRASE`, by a passphrase (Argon2id). Host names, user names, environment variables, port-knocking sequences, snippets and settings in the vault file are **not** encrypted, and neither is private key text placed directly in a server's or identity's key field (for example from a Glyph Mobile `.glyph` import) instead of in the Vault key store, and the file has no integrity protection. The README's [Vault data at rest](README.md#vault-data-at-rest) section has the details.
- Never silently replace or empty the vault: a damaged or newer vault file, or a missing key, stops Glyph with an error; saves are atomic and keep the previous file as a backup.
- Encrypt `.glyph` export files and sync snapshots with a key derived from a password you choose (scrypt, then AES-256-GCM), so the file is only as strong as that password. Sync to WebDAV requires `https://` unless you opt in to plain HTTP.
- Ask before trusting a server's host key in the desktop app and the CLI, and refuse unknown or changed host keys for connections started by AI agents unless you opt in (changed keys are always refused for agents).
- Restrict the local HTTP API to `127.0.0.1`, require a bearer token stored in `~/.glyph/mcp_token` that is replaced every time the desktop app starts, and let you set agent access to off, read-only or full (see [`docs/MCP.md`](docs/MCP.md)).
- Refuse to install an update whose SHA-256 is not listed in the release's `SHA256SUMS.txt` or does not match it.

What it does not protect against:

- **Other software running as your user.** Anything running under your account can ask the keychain for the vault key, read the API token file, or read the app's memory. Glyph does not defend against malware on your own machine.
- **An AI agent you connect over MCP.** At the `full` access level, MCP tools can run any command and read, write and delete files on every saved server, with the rights of the saved SSH user, and text the agent reads from those servers can try to steer it (prompt injection). At `read-only` an agent can still read anything those logins can read. Treat a connected agent as having that access. See [`docs/MCP.md`](docs/MCP.md).
- **A compromised release channel.** Release binaries are not code-signed, and the update check compares a download with the `SHA256SUMS.txt` in the same GitHub release. That detects a corrupted download; it does not prove who built the binary, because whoever can replace a release's files can replace its checksum file too. Trust in a release rests on HTTPS and on the security of the GitHub repository and its workflows.
- **Flaws in bundled native code.** The optional built-in ZeroTier support loads the C++ `libzt` library into the Glyph process. The Windows copy is a prebuilt binary whose exact upstream version is unrecorded; see [`assets/libzt/PROVENANCE.md`](assets/libzt/PROVENANCE.md). The library is loaded only when a ZeroTier feature is used. Its node identity is stored by `libzt` in Glyph's data directory, outside the encrypted vault.

The App Lock is a passcode screen in front of the application. While it is up, the windows, the tray's server list and the agent API are blocked, and wrong guesses are slowed down after five attempts. It is not encryption: the vault encryption key comes from the keychain or key file described above, not from the passcode, and is loaded before the passcode is asked for. Open SSH sessions and tunnels stay up while the app is locked, and anyone who can edit the vault file can turn the lock off.

## Advisory: malicious code in two commits of the legacy Electron history (September 2026)

This section states only what the git history of this repository shows. It does not explain how the code got there, because the repository does not show that.

**What.** Two commits on the old Electron (v2) code line contain an obfuscated JavaScript payload appended to `postcss.config.js`, a file that Node.js executes during a front-end build. In those commits the file is 26,376 bytes; before and after, it is 82 and 83 bytes. The payload sits on line 6 behind a long run of spaces and contains `eval` and `require` calls.

**Which commits.**

| Commit | Date (author) | State of `postcss.config.js` |
|---|---|---|
| `f15f22b` | 2026-09-17 | Payload added. The commit message is copied from the commit before it (`35886d5`), and its committer name (`Salman`) differs from the name on the surrounding commits (`Salman Toha`). |
| `8292526` | 2026-09-22 | Payload still present (the file is unchanged by this commit). |
| `89c5a95` | 2026-09-22 | Payload removed ("chore: purge residual malicious payload"). |

Both affected commits are ancestors of `main` and of `legacy-electron`, so they are still reachable in the public history.

**What is not affected.**

- No release tag points at an affected tree. Of the 27 tags in the repository, the ones created before the incident (up to `v2.7.3`) do not contain `f15f22b`, and every tag that does contain it (`v2.7.4` onwards) also contains the removal commit `89c5a95`. In every tag the file is either 82 or 83 bytes or, from `v3.0.0`, absent.
- The current tree is clean. `postcss.config.js` no longer exists (v3 is a Rust codebase with no Node.js build), and the payload's indicator strings appear only in the detection patterns of [`.github/workflows/security-guard.yml`](.github/workflows/security-guard.yml) and in the check command below.

**What the repository cannot show.** Tags describe source trees, not binaries. The history cannot tell you whether anything was built or run from the two affected commits, on any machine, between 2026-09-17 and 2026-09-22.

**What you should do.**

- Do not build or run the front-end tooling of commits `f15f22b` or `8292526` (for example while bisecting the `legacy-electron` history). Git itself does not execute the file, but anything that loads the PostCSS configuration does: the `npm` build and dev scripts, and editor extensions that read PostCSS or Tailwind configuration from an opened folder.
- If you did build from a checkout of either commit, treat that machine and the credentials on it as compromised.

**How to check for yourself.**

```bash
# Size of the file in the affected and neighbouring commits (82, 26376, 26376, 83)
for c in 35886d5 f15f22b 8292526 89c5a95; do git cat-file -s "$c:postcss.config.js"; done

# Tags that contain the bad commit but not its removal (prints nothing)
comm -23 <(git tag --contains f15f22b | sort) <(git tag --contains 89c5a95 | sort)

# Size of the file in every tag (82, 83, or an error where the file does not exist)
for t in $(git tag); do printf '%s ' "$t"; git cat-file -s "$t:postcss.config.js" 2>&1 | tail -n 1; done

# Indicator strings in the current tree (matches only the tripwire workflow and this file)
git grep -n -I -E 'withRpcEndpoints|candidateBlocks|GSkqNNyuJw'
```
