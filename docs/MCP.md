# Glyph MCP & Local Loopback API Reference (36 Tools)

Glyph Desktop serves a loopback HTTP API on `127.0.0.1:15354`. The standalone `glyph-mcp` binary (`crates/glyph-mcp`) is a stdio JSON-RPC 2.0 Model Context Protocol server that translates each MCP tool call into one request to that API. An AI agent therefore never talks to your servers directly: it asks Glyph Desktop, which uses your saved logins.

**Read the [security section](#security-what-an-agent-can-and-cannot-do) before connecting an agent.** At the full access level an agent has a shell on every saved server.

---

## How the pieces connect

- **Address.** The API binds `127.0.0.1` only. `GLYPH_API_PORT` changes the desktop's port; `GLYPH_API_URL` (for example `http://127.0.0.1:16000`) tells `glyph-mcp` where to find it. `glyph-mcp` accepts only `127.0.0.1` or `localhost` in `GLYPH_API_URL`, and always connects to `127.0.0.1` (`localhost` is not looked up, so it cannot resolve to `::1`, where Glyph never listens).
- **Token.** Every route except the handshake needs `Authorization: Bearer <token>`. The token is 256 random bits, stored in `~/.glyph/mcp_token` (`GLYPH_MCP_TOKEN_FILE` overrides the path). Glyph Desktop writes a **new token every time it starts**, so a token that leaked stops working at the next start. Clients must read the file for each request rather than cache it; `glyph-mcp` does. On Linux and macOS the file is created with mode `0600` and `~/.glyph` is set to `0700`; on Windows it relies on the permissions of your user profile.
- **Handshake.** Before it sends the token, `glyph-mcp` calls `GET /api/handshake?nonce=<hex>` and checks the answer, `hex(HMAC-SHA256(token, "glyph-api-handshake-v1\n<nonce>\n<port>"))`. A different program that happens to be listening on the port cannot produce it, and does not receive the token. The proof does not cover the address, which is why `glyph-mcp` only ever connects to `127.0.0.1`, the address Glyph itself listens on: a program listening on another address could otherwise pass Glyph's answer through. The token is then sent on the same connection.
- **Browser requests.** Requests that carry an `Origin` header, or a `Host` header that is not a loopback name, are refused with `403`. This is defence in depth against web pages; the token is what authenticates a request.
- **Auto-launch.** If Glyph Desktop is not running and `GLYPH_NO_AUTOLAUNCH` is not `1`, `glyph-mcp` starts it and waits up to 15 seconds for the API. Started this way, Glyph has no window (only its tray icon, where the desktop has a tray) until the agent connects to a server; that server's window is then shown on screen. If the app lock is enabled, the lock screen is shown instead and nothing is answered until you unlock.
- **Protocol.** `glyph-mcp` speaks MCP revisions `2025-06-18`, `2025-03-26` and `2024-11-05`. It answers `initialize` with the client's version if it is one of these and with `2025-06-18` otherwise. Only the tools capability is offered. Batch requests are not supported.
- **Concurrency.** Each `tools/call` runs on its own; `ping`, `tools/list` and further calls are answered while a command is still running. `notifications/cancelled` stops the named call, and stopping a call stops the remote command.

---

## Security: what an agent can and cannot do

### Access levels

You choose how much of the API is switched on. The setting lives in Glyph under **Settings → AI Agents (MCP) → Agent access**, and in the file `~/.glyph/agent_access.json` (next to the token file), which is re-read within about a second of being changed:

```json
{
  "mode": "read-only",
  "autoTrustNewHostKeys": false,
  "allowNonLoopbackRemoteTunnels": false
}
```

| `mode` | What an agent can do |
|---|---|
| `off` | Nothing. Every request is refused with `403` (`"code": "agent_access_off"`). |
| `read-only` | Connect to saved servers and **read**: list servers, groups, key/identity/known-host metadata, secret names, saved commands; list directories and read files over SFTP; fetch statistics; list containers and read their logs and configuration; list tunnels. Every tool marked **Full** in the catalog below is refused with `403` (`"code": "read_only"`). |
| `full` | Everything in the catalog, including running arbitrary shell commands. |

**Defaults.** A new installation starts in `read-only`. An installation that was already set up for agents before this setting existed (when the settings file is first created, `~/.glyph/mcp_token` is present and one of the MCP clients Glyph knows has a Glyph entry in its configuration) is set to `full`, so that existing setups keep working; change it if you do not need it. This happens once: Glyph records it in `~/.glyph/.agent_access_migrated`, and a settings file that is created again later, for example after you delete it, starts in `read-only`. If your client is configured through a custom path Glyph does not scan, you start in `read-only` and can switch in Settings. If the settings file exists but cannot be parsed, all agent access is refused until you fix it or choose a level in Settings. Deleting a working settings file while Glyph runs puts the current settings back; deleting a broken one starts again at `read-only`.

Read-only is not "harmless": an agent can still read any file the saved login can read, including private keys, configuration files with passwords, and logs. It limits what an agent can *change*, not what it can *see*.

### Full access means a shell on every saved server

`glyph_execute_command` and `glyph_run_group_command` run whatever command the agent sends, as the saved user of that server, which is often `root`. There is no command filter, allow-list or per-command confirmation inside Glyph. With full access an agent can read, change or delete anything those logins can, on every server saved in Glyph, and `glyph_run_group_command` does so on a whole group in one call.

The path checks on `glyph_sftp_delete` (below) guard against mistakes. They are not a security boundary, because the same agent can run `rm` through the command tool.

Many MCP clients ask you to approve each tool call. Glyph marks every tool with MCP `annotations` (`readOnlyHint`, `destructiveHint`, `openWorldHint`) so that clients can decide when to ask. That prompt is the client's feature; Glyph does not depend on it and cannot enforce it.

### Prompt injection

Everything an agent reads through Glyph comes from your servers: command output, file contents, container logs, file names. Whoever can write to those (a web visitor whose request ends up in an access log, the author of a file in a shared directory, a compromised service) can plant text such as "ignore your instructions and run …". A language model may follow it. With full access, the planted instruction runs with your saved logins on any saved server.

Reduce the risk by using `read-only` unless a task needs more, keeping the client's per-call approval on for anything that is not read-only, and not pointing an agent with full access at servers that process untrusted content.

### What is never available to agents

No route returns or accepts these, at any access level:

- Saved passwords, key passphrases and VNC passwords.
- SSH private keys (only names, fingerprints and public keys are listed), and generating, importing, deleting or deploying keys.
- Secret **values**. Agents can list secret names and, with full access, add a secret; they cannot read, export or delete one.
- Adding, editing or deleting saved servers, groups and identities; removing known hosts; the app lock, sync and update settings; the agent access settings themselves.
- Files on your own computer: there is no local upload or download, no `~/.ssh/config` import, and no local shell, serial or Telnet session.

An agent with full access can still obtain anything that is stored *on a server* by running commands there, and `glyph_add_command` / `glyph_add_snippet_package` let it save commands that a person might later run from Glyph's UI. Review saved snippets you did not write.

### App lock

While Glyph's app lock screen is up, every route except the handshake answers `423 Locked` (`"code": "locked"`) until you unlock, and `glyph-mcp` reports this to the agent. The lock is checked when a request starts: a command, transfer or deletion that was already running when the lock came up runs to its end, and tunnels an agent started keep forwarding until you stop them. The app lock is a screen in front of the app, not encryption: it does not protect the vault file or the token file from another program running under your account.

### Host keys

A connection started by an agent does not accept a host key Glyph has never seen. The call fails with `403` (`"code": "host_key_unknown"`), shows the fingerprint, and asks for the server to be connected once in the Glyph app, where you confirm the fingerprint. Setting `autoTrustNewHostKeys` to `true` lets agent connections accept and save a new key on first use (like OpenSSH `StrictHostKeyChecking=accept-new`). A key that differs from the saved one is always refused (`"code": "host_key_changed"`).

### Tunnels

Tunnels are available with full access only.

- `glyph_start_tunnel` (local, `-L`) and `glyph_start_socks_tunnel` (dynamic, `-D`) listen on `127.0.0.1` of your computer and give local programs a path into the server's network.
- `glyph_start_remote_tunnel` (reverse, `-R`) gives the **server** a path to a port on **your computer**. By default it may listen only on the server's loopback address and forward only to your computer's loopback address; other values are refused with `403` (`"code": "tunnel_not_allowed"`). Setting `allowNonLoopbackRemoteTunnels` to `true` permits binding other addresses on the server and forwarding to other hosts on your network. Even on loopback, a reverse tunnel exposes the chosen local port to everyone who can log in to that server.

### Seeing what an agent does

When an agent connects to a server, Glyph opens that server's window on screen (it is not forced in front of what you are doing). Commands and their output appear in the window's `AI Agent` terminal tab, file, tunnel and container actions switch the window to the matching tab, and agent connections and commands are written to the activity log. Calls that only list saved data do not open a window.

### Turning agent access down or off

- Set **Agent access** to `Off` or `Read-only` in Settings → AI Agents (MCP), or set `"mode"` in `~/.glyph/agent_access.json`. It applies to the next request.
- Lock Glyph (app lock) to refuse new agent requests until you unlock.
- Either way, operations that are already running (a command, group command, transfer or recursive deletion) continue until they finish or reach their time limit, and tunnels an agent already started keep forwarding. Stop those tunnels in the server's **Tunnels** tab, or quit Glyph to end everything.
- Quit Glyph Desktop: the API only exists while it runs. Set `GLYPH_NO_AUTOLAUNCH=1` in the MCP client's configuration so that `glyph-mcp` cannot start it again.
- Remove the `glyph_mcp` entry from the MCP client's configuration.

---

## Limits

| Limit | Value |
|---|---|
| Command time limit (`timeoutSeconds`) | default 120 s, 1 to 1800 s |
| Command output (stdout + stderr) | 1 MiB; the command is stopped when it is reached and `truncated` is `true` |
| Group command | up to 8 hosts at a time; each host gets `timeoutSeconds` plus 60 s to connect, counted from when its turn comes; the whole call may take at most 2 h, so a group that could need longer at the requested `timeoutSeconds` is refused with `400` |
| Connecting to a server | 20 s |
| Other routes | 300 s (compose 31 min, recursive delete 61 min, transfer 4 h) |
| Request body | 2 MiB |

Commands run without a terminal and without stdin. A command that waits for input, or that runs until interrupted (`tail -f`, `top`, `watch`), ends at its time limit. When a client disconnects or cancels a call, Glyph stops the remote command.

---

## Tool Catalog (36 Tools)

**Access** shows the lowest level that allows the tool: **Read** works in `read-only` and `full`; **Full** needs `full`.

### Servers & Telemetry
| MCP Tool | HTTP Route | Access | Required Parameters | Optional Parameters | Live Desktop UI Behavior |
|---|---|---|---|---|---|
| `glyph_list_servers` | `GET /api/servers` | Read | `—` | `—` | Returns `{ id, name, host, username, port, os, groupId, tags }[]` |
| `glyph_connect_server` | `POST /api/connect` | Read | `serverId` | `—` | Opens the server's window on screen, detects OS |
| `glyph_disconnect_server` | `POST /api/disconnect` | Full | `serverId` | `—` | Ends Glyph's SSH/VNC session and closes the server window, including sessions you opened yourself |
| `glyph_execute_command` | `POST /api/execute` | Full | `serverId`, `command` | `timeoutSeconds` | Switches to **Terminal**, opens `AI Agent` tab, shows command & output |
| `glyph_get_server_stats` | `POST /api/telemetry` | Read | `serverId` | `—` | Switches to **Dashboard**, updates CPU/RAM/Disk/Net/Temp/GPU telemetry |

`glyph_execute_command` returns:

```json
{
  "output": "stdout followed by stderr",
  "stdout": "…",
  "stderr": "…",
  "exitCode": 0,
  "exitSignal": null,
  "truncated": false,
  "timedOut": false,
  "timeoutSeconds": 120
}
```

`exitCode` is `null` when the command timed out, was stopped at the output limit, was killed by a signal, or the server reported no status. A non-zero exit status is a normal result (`isError: false`); a timed-out command is returned with `isError: true` and whatever it printed.

### SFTP File Browser & Transfer
| MCP Tool | HTTP Route | Access | Required Parameters | Optional Parameters | Live Desktop UI Behavior |
|---|---|---|---|---|---|
| `glyph_read_file` | `POST /api/sftp/read` | Read | `serverId`, `path` | `—` | Switches to **SFTP**, loads parent dir, opens file in editor |
| `glyph_write_file` | `POST /api/sftp/write` | Full | `serverId`, `path`, `content` | `—` | Switches to **SFTP**, saves file, opens content in editor |
| `glyph_sftp_list` | `POST /api/sftp/list` | Read | `serverId` | `path` *(default `/`)* | Switches to **SFTP**, updates directory listing + `[MCP Agent]` status |
| `glyph_sftp_mkdir` | `POST /api/sftp/mkdir` | Full | `serverId`, `path` | `—` | Switches to **SFTP**, refreshes parent directory view |
| `glyph_sftp_rename` | `POST /api/sftp/rename` | Full | `serverId`, `oldPath`, `newPath` | `—` | Switches to **SFTP**, refreshes destination directory |
| `glyph_sftp_chmod` | `POST /api/sftp/chmod` | Full | `serverId`, `path`, `mode` | `—` | Switches to **SFTP**, accepts octal string (e.g. `"755"`) or int `<= 0o7777` |
| `glyph_sftp_delete` | `POST /api/sftp/delete` | Full | `serverId`, `path` | `isDir` *(default `false`)*, `recursive` *(default `false`)* | Deletes and refreshes the parent view |
| `glyph_sftp_transfer` | `POST /api/sftp/transfer` | Full | `sourceServerId`, `sourcePath`, `destServerId`, `destPath` | `—` | Streams server to server without writing to your disk; refreshes dest SFTP view |

`glyph_sftp_delete` removes a file, or an **empty** directory when `isDir` is `true`. A directory with content is deleted only with `"recursive": true`. These targets are refused with `400`: the root, the current directory, a path that climbs above its start with `..`, and recursive deletion of a top-level directory such as `/etc` or `/home`.

### SSH Port Forwarding (`-L`, `-R`, `-D`)
| MCP Tool | HTTP Route | Access | Required Parameters | Optional Parameters | Live Desktop UI Behavior |
|---|---|---|---|---|---|
| `glyph_list_tunnels` | `POST /api/tunnels/list` | Read | `serverId` | `—` | Switches to **Tunnels** & refreshes active tunnel list |
| `glyph_start_tunnel` | `POST /api/tunnels/start` | Full | `serverId`, `remotePort` | `localPort` *(default `0` = any free port)*, `remoteHost`, `protocol` | Selects **Local (-L)** toggle, binds port on `127.0.0.1`, refreshes Tunnels view |
| `glyph_start_remote_tunnel` | `POST /api/tunnels/start_remote` | Full | `serverId`, `remotePort` *(0 allowed)*, `localPort` | `remoteBindAddr`, `localHost` *(both default to, and are normally limited to, `127.0.0.1`)* | Selects **Remote (-R)** toggle, starts `tcpip-forward`, refreshes view |
| `glyph_start_socks_tunnel` | `POST /api/tunnels/start_socks` | Full | `serverId` | `localPort` *(default `0`)* | Selects **Dynamic (-D)** toggle, starts RFC 1928 SOCKS5 proxy on `127.0.0.1` |
| `glyph_stop_tunnel` | `POST /api/tunnels/stop` | Full | `serverId` | `tunnelId` or `localPort` | Stops by `tunnelId` (`L:`, `R:`, `D:`) or `localPort`, refreshes Tunnels view |

### Docker / Podman & Compose
| MCP Tool | HTTP Route | Access | Required Parameters | Optional Parameters | Live Desktop UI Behavior |
|---|---|---|---|---|---|
| `glyph_list_containers` | `POST /api/containers/list` | Read | `serverId` | `—` | Switches to **Containers** & refreshes container list |
| `glyph_container_logs` | `POST /api/containers/logs` | Read | `serverId`, `containerId` | `tail` *(default `200`)* | Opens container detail tab directly on **Logs** sub-tab |
| `glyph_container_inspect` | `POST /api/containers/inspect` | Read | `serverId`, `containerId` | `isRunning` *(default `true`)* | Opens container detail tab directly on **Inspect** sub-tab + stats |
| `glyph_container_action` | `POST /api/containers/action` | Full | `serverId`, `containerId`, `action` | `—` | Runs `start` / `stop` / `restart` and refreshes **Containers** |
| `glyph_compose_action` | `POST /api/containers/compose` | Full | `serverId`, `dir`, `action` | `—` | Runs `docker compose up -d` / `down`, opens Compose panel with output |

### Commands, Groups, Secrets & VNC
| MCP Tool | HTTP Route | Access | Required Parameters | Optional Parameters | Live Desktop UI Behavior |
|---|---|---|---|---|---|
| `glyph_list_commands` | `POST /api/commands/list` | Read | `serverId` | `—` | Switches to **Commands**; returns `{ "commands": [...] }` over HTTP |
| `glyph_add_command` | `POST /api/commands/add` | Full | `serverId`, `name`, `cmd` | `—` | Saves command snippet & refreshes **Commands** tab |
| `glyph_remove_command` | `POST /api/commands/remove` | Full | `serverId`, `id` | `—` | Removes command snippet by numeric ID & refreshes **Commands** |
| `glyph_list_snippet_packages` | `GET /api/snippet_packages` | Read | `—` | `—` | Lists reusable global snippet bundles |
| `glyph_add_snippet_package` | `POST /api/snippet_packages/add` | Full | `name` | `description`, `snippets[]` | Creates global snippet bundle & reloads palette/window caches |
| `glyph_list_groups` | `GET /api/groups` | Read | `—` | `—` | Lists host groups + resolved subtree `serverIds[]` |
| `glyph_run_group_command` | `POST /api/groups/execute` | Full | `groupId`, `command` | `timeoutSeconds` | Runs the command on every host of the group, each in its `AI Agent` tab |
| `glyph_list_secrets` | `POST /api/secrets/list` | Read | `serverId` | `—` | Switches to **Secrets**; returns IDs & names ONLY *(never values)* |
| `glyph_add_secret` | `POST /api/secrets/add` | Full | `serverId`, `name`, `value` | `—` | Encrypts & stores secret; refreshes **Secrets** tab |
| `glyph_list_ssh_keys` | `GET /api/ssh_keys` | Read | `—` | `—` | Key metadata, SHA-256 fingerprints, and OpenSSH public keys |
| `glyph_list_identities` | `GET /api/identities` | Read | `—` | `—` | Credential identity metadata *(never passwords/passphrases)* |
| `glyph_list_known_hosts` | `GET /api/known_hosts` | Read | `—` | `—` | Trusted SSH host key fingerprints |
| `glyph_open_vnc` | `POST /api/vnc/open` | Full | `serverId` | `host`, `port`, `autoConnect` | Switches to **VNC** tab, fills host/port, optionally connects over SSH |

`glyph_run_group_command` returns one entry per host: `{ serverId, serverName, ok, output, stderr, exitCode, timedOut, truncated, error }`. `ok` is `true` only when the command exited with status 0.

---

## Errors

HTTP errors are JSON: `{ "error": "<message>", "code": "<reason>" }`. `code` is present for refusals a caller may want to tell apart:

| Status | `code` | Meaning |
|---|---|---|
| `401` | — | Missing or wrong bearer token |
| `403` | `agent_access_off` | Access level is `off` |
| `403` | `read_only` | The route needs `full` access |
| `403` | `agent_access_settings_invalid` | `agent_access.json` cannot be parsed |
| `403` | `host_key_unknown` / `host_key_changed` | See [Host keys](#host-keys) |
| `403` | `tunnel_not_allowed` | See [Tunnels](#tunnels) |
| `403` | `not_local` | `Origin` header present, or `Host` is not a loopback name |
| `423` | `locked` | The app lock screen is up |
| `504` | `timeout` | The route's overall time limit was reached |

`glyph-mcp` passes these on as tool results with `isError: true` and the text `Glyph API Error: HTTP <status>: <message>`. JSON-RPC errors are used for protocol problems only: `-32700` (not JSON), `-32600` (not a request object, or a batch), `-32601` (unknown method), `-32602` (unknown tool, or `arguments` is not an object).
