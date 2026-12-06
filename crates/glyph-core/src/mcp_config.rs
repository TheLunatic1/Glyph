use anyhow::{anyhow, bail, Context, Result};
use directories::BaseDirs;
use serde_json::{json, Map, Value};
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum McpClientId {
    Antigravity,
    Claude,
    ClaudeCode,
    Cursor,
    VsCode,
}

impl McpClientId {
    pub const ALL: [Self; 5] = [
        Self::Antigravity,
        Self::Claude,
        Self::ClaudeCode,
        Self::Cursor,
        Self::VsCode,
    ];

    pub fn id_str(self) -> &'static str {
        match self {
            Self::Antigravity => "antigravity",
            Self::Claude => "claude",
            Self::ClaudeCode => "claudecode",
            Self::Cursor => "cursor",
            Self::VsCode => "vscode",
        }
    }

    pub fn display_name(self) -> &'static str {
        match self {
            Self::Antigravity => "Antigravity IDE",
            Self::Claude => "Claude Desktop",
            Self::ClaudeCode => "Claude Code (CLI)",
            Self::Cursor => "Cursor",
            Self::VsCode => "VS Code",
        }
    }

    pub fn badge_tag(self) -> &'static str {
        match self {
            Self::Antigravity => "AGY",
            Self::Claude => "CD",
            Self::ClaudeCode => "CC",
            Self::Cursor => "CUR",
            Self::VsCode => "VSC",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum McpConfigFormat {
    McpServers,
    VsCode,
    Custom,
}

impl std::fmt::Display for McpConfigFormat {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::McpServers => write!(f, "mcpServers — Standard (Claude, Cursor, Antigravity)"),
            Self::VsCode => write!(f, "mcp.servers — VS Code / GitHub Copilot"),
            Self::Custom => write!(f, "Custom key — Dot-separated path"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum McpClientStatus {
    Configured,
    LegacyOutdated,
    NotConfigured,
    NotInstalled,
}

#[derive(Debug, Clone)]
pub struct McpClientInfo {
    pub id: McpClientId,
    pub name: &'static str,
    pub config_path: PathBuf,
    pub format: McpConfigFormat,
    pub status: McpClientStatus,
}

pub fn resolve_mcp_binary_path() -> PathBuf {
    let bin_name = if cfg!(windows) {
        "glyph-mcp.exe"
    } else {
        "glyph-mcp"
    };
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let sibling = dir.join(bin_name);
            if sibling.exists() {
                return sibling;
            }
        }
    }
    PathBuf::from(bin_name)
}

pub fn client_config_path(id: McpClientId) -> Option<PathBuf> {
    let base = BaseDirs::new()?;
    let home = base.home_dir();
    let config_roaming = base.config_dir();
    let _ = &config_roaming;

    let path = match id {
        McpClientId::Antigravity => home.join(".gemini").join("config").join("mcp_config.json"),
        McpClientId::Claude => {
            #[cfg(target_os = "windows")]
            {
                config_roaming
                    .join("Claude")
                    .join("claude_desktop_config.json")
            }
            #[cfg(target_os = "macos")]
            {
                home.join("Library")
                    .join("Application Support")
                    .join("Claude")
                    .join("claude_desktop_config.json")
            }
            #[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
            {
                let _ = home;
                config_roaming
                    .join("Claude")
                    .join("claude_desktop_config.json")
            }
        }
        McpClientId::ClaudeCode => home.join(".claude.json"),
        McpClientId::Cursor => home.join(".cursor").join("mcp.json"),
        McpClientId::VsCode => {
            #[cfg(target_os = "macos")]
            {
                home.join("Library")
                    .join("Application Support")
                    .join("Code")
                    .join("User")
                    .join("settings.json")
            }
            #[cfg(not(target_os = "macos"))]
            {
                config_roaming
                    .join("Code")
                    .join("User")
                    .join("settings.json")
            }
        }
    };
    Some(path)
}

pub fn client_format(id: McpClientId) -> McpConfigFormat {
    match id {
        McpClientId::VsCode => McpConfigFormat::VsCode,
        _ => McpConfigFormat::McpServers,
    }
}

/// Returns `true` if a `glyph_mcp` JSON entry invokes Node.js against a legacy Electron `mcp.js` entrypoint.
pub fn is_legacy_electron_mcp_entry(entry: &Value) -> bool {
    let Some(cmd) = entry.get("command").and_then(Value::as_str) else {
        return false;
    };
    let base = cmd
        .trim()
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    if base != "node" && base != "node.exe" {
        return false;
    }
    entry
        .get("args")
        .and_then(Value::as_array)
        .is_some_and(|args| {
            args.iter().filter_map(Value::as_str).any(|arg| {
                let norm = arg.trim().replace('\\', "/").to_ascii_lowercase();
                norm == "mcp.js"
                    || norm.ends_with("/mcp.js")
                    || norm == "src/mcp/index.js"
                    || norm.ends_with("/src/mcp/index.js")
            })
        })
}

pub fn detect_client_status(config_path: &Path, format: McpConfigFormat) -> McpClientStatus {
    if config_path.exists() {
        let parsed = fs::read_to_string(config_path)
            .ok()
            .and_then(|s| parse_jsonc_document(strip_bom(&s)).ok());
        if let Some(v) = parsed {
            let entry = match format {
                McpConfigFormat::VsCode => &v["mcp"]["servers"]["glyph_mcp"],
                _ => &v["mcpServers"]["glyph_mcp"],
            };
            if !entry.is_null() {
                return if is_legacy_electron_mcp_entry(entry) {
                    McpClientStatus::LegacyOutdated
                } else {
                    McpClientStatus::Configured
                };
            }
        }
        return McpClientStatus::NotConfigured;
    }
    if config_path.parent().is_some_and(Path::exists) {
        McpClientStatus::NotConfigured
    } else {
        McpClientStatus::NotInstalled
    }
}

pub fn scan_mcp_clients() -> Vec<McpClientInfo> {
    McpClientId::ALL
        .iter()
        .filter_map(|&id| {
            let config_path = client_config_path(id)?;
            let format = client_format(id);
            let status = detect_client_status(&config_path, format);
            Some(McpClientInfo {
                id,
                name: id.display_name(),
                config_path,
                format,
                status,
            })
        })
        .collect()
}

pub fn build_config_snippet(
    format: McpConfigFormat,
    custom_key: Option<&str>,
    mcp_bin_path: &Path,
) -> String {
    let cmd = mcp_bin_path.to_string_lossy().replace('\\', "/");
    let mut root = json!({});
    let _ = merge_mcp_entry(&mut root, format, custom_key, &cmd);
    serde_json::to_string_pretty(&root).unwrap_or_default()
}

pub fn auto_install_mcp_client(id: McpClientId, mcp_bin_path: &Path) -> Result<PathBuf> {
    let config_path =
        client_config_path(id).ok_or_else(|| anyhow!("Unable to resolve user config directory"))?;
    let format = client_format(id);
    write_mcp_config_at(&config_path, format, None, mcp_bin_path)?;
    Ok(config_path)
}

/// Upgrades an existing `LegacyOutdated` Electron v2 MCP config entry in-place to `mcp_bin_path`.
pub fn migrate_legacy_config_at(
    config_path: &Path,
    format: McpConfigFormat,
    mcp_bin_path: &Path,
) -> Result<bool> {
    if !mcp_bin_path.is_file() {
        return Ok(false);
    }
    if detect_client_status(config_path, format) != McpClientStatus::LegacyOutdated {
        return Ok(false);
    }
    write_mcp_config_at(config_path, format, None, mcp_bin_path)?;
    Ok(true)
}

/// Scans known MCP client config files and auto-migrates any legacy Electron v2 `mcp.js` entries.
pub fn migrate_legacy_mcp_clients(mcp_bin_path: &Path) -> Vec<(McpClientId, PathBuf)> {
    if !mcp_bin_path.is_file() {
        return Vec::new();
    }
    let mut upgraded = Vec::new();
    for &id in &McpClientId::ALL {
        let Some(config_path) = client_config_path(id) else {
            continue;
        };
        if !config_path.exists() {
            continue;
        }
        let format = client_format(id);
        match migrate_legacy_config_at(&config_path, format, mcp_bin_path) {
            Ok(true) => upgraded.push((id, config_path)),
            Ok(false) => {}
            Err(e) => {
                log::warn!(
                    "Failed migrating legacy MCP config {}: {e}",
                    config_path.display()
                );
            }
        }
    }
    upgraded
}

/// Suffix marker of the backup written next to a client config before Glyph changes it:
/// `<file name>.glyph-backup-<UTC yyyymmdd-HHMMSS>`.
pub const MCP_CONFIG_BACKUP_MARKER: &str = ".glyph-backup-";

/// Adds or replaces the `glyph_mcp` entry in another application's JSON config file.
///
/// The file belongs to that application, so this never rewrites it wholesale: the entry is
/// spliced into the existing text (comments, key order and formatting are kept), the result is
/// checked to differ from the original by exactly that entry, a timestamped backup of the
/// original bytes is written next to it, and the new text replaces the file atomically. If the
/// file cannot be read or is not a JSON object (comments and trailing commas are accepted), it is
/// left untouched and an error is returned.
pub fn write_mcp_config_at(
    config_path: &Path,
    format: McpConfigFormat,
    custom_key: Option<&str>,
    mcp_bin_path: &Path,
) -> Result<()> {
    let cmd = mcp_bin_path.to_string_lossy().replace('\\', "/");
    let entry = mcp_entry_value(format, &cmd);
    let key_path = mcp_entry_key_path(format, custom_key);

    // Edit the real file when the config is a symlink (dotfile managers), not the link itself.
    let target_path = match fs::symlink_metadata(config_path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            fs::canonicalize(config_path).with_context(|| {
                format!(
                    "Could not resolve the link {}. Nothing was changed.",
                    config_path.display()
                )
            })?
        }
        Ok(_) => config_path.to_path_buf(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => config_path.to_path_buf(),
        Err(e) => {
            return Err(anyhow!(
                "Could not inspect {}: {e}. The file was not changed.",
                config_path.display()
            ))
        }
    };

    let original: Option<Vec<u8>> = match fs::read(&target_path) {
        Ok(bytes) => Some(bytes),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => {
            return Err(anyhow!(
                "Could not read {}: {e}. The file was not changed.",
                target_path.display()
            ))
        }
    };

    let Some(original) = original else {
        if let Some(parent) = target_path.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("Failed to create directory {}", parent.display()))?;
        }
        let mut root = json!({});
        merge_mcp_entry(&mut root, format, custom_key, &cmd)?;
        let serialized = serde_json::to_string_pretty(&root)?;
        return write_file_atomic(&target_path, serialized.as_bytes(), None);
    };

    let unchanged_hint =
        "The file was left unchanged; copy the snippet and add the glyph_mcp entry by hand.";
    let raw = std::str::from_utf8(&original).map_err(|_| {
        anyhow!(
            "{} is not UTF-8 text, so Glyph will not edit it. {unchanged_hint}",
            target_path.display()
        )
    })?;
    let (bom, body) = match raw.strip_prefix('\u{feff}') {
        Some(rest) => ("\u{feff}", rest),
        None => ("", raw),
    };

    let new_body = if body.trim().is_empty() {
        let mut root = json!({});
        merge_mcp_entry(&mut root, format, custom_key, &cmd)?;
        serde_json::to_string_pretty(&root)?
    } else {
        let parsed = parse_jsonc_document(body).map_err(|e| {
            anyhow!(
                "{} is not valid JSON ({e}), so Glyph will not edit it. {unchanged_hint}",
                target_path.display()
            )
        })?;
        if !parsed.is_object() {
            bail!(
                "{} does not contain a JSON object at the top level, so Glyph will not edit it. {unchanged_hint}",
                target_path.display()
            );
        }
        let mut expected = parsed;
        merge_mcp_entry(&mut expected, format, custom_key, &cmd)
            .map_err(|e| anyhow!("{}: {e}. {unchanged_hint}", target_path.display()))?;

        let segments: Vec<&str> = key_path.iter().map(String::as_str).collect();
        let edited = jsonc_set_path(body, &segments, &entry).map_err(|e| {
            anyhow!(
                "Could not safely edit {} ({e}). {unchanged_hint}",
                target_path.display()
            )
        })?;
        // The spliced text must be the original document plus exactly the glyph_mcp entry.
        match parse_jsonc_document(&edited) {
            Ok(v) if v == expected => {}
            _ => bail!(
                "Could not safely edit {}: the edited text did not verify. {unchanged_hint}",
                target_path.display()
            ),
        }
        edited
    };

    if new_body == body {
        return Ok(());
    }

    write_config_backup(&target_path, &original)?;
    let mut out = String::with_capacity(bom.len() + new_body.len());
    out.push_str(bom);
    out.push_str(&new_body);
    write_file_atomic(&target_path, out.as_bytes(), Some(&target_path))
}

fn write_config_backup(target: &Path, original: &[u8]) -> Result<PathBuf> {
    use std::io::Write;
    let name = target
        .file_name()
        .ok_or_else(|| anyhow!("{} has no file name", target.display()))?
        .to_string_lossy()
        .into_owned();
    let stamp = chrono::Utc::now().format("%Y%m%d-%H%M%S");
    for attempt in 0..100u32 {
        let suffix = if attempt == 0 {
            String::new()
        } else {
            format!("-{attempt}")
        };
        let backup =
            target.with_file_name(format!("{name}{MCP_CONFIG_BACKUP_MARKER}{stamp}{suffix}"));
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&backup)
        {
            Ok(mut f) => {
                let written = f.write_all(original).and_then(|()| f.sync_all());
                if let Err(e) = written {
                    drop(f);
                    let _ = fs::remove_file(&backup);
                    return Err(anyhow!(
                        "Could not write backup {}: {e}. {} was not changed.",
                        backup.display(),
                        target.display()
                    ));
                }
                if let Ok(meta) = fs::metadata(target) {
                    let _ = fs::set_permissions(&backup, meta.permissions());
                }
                return Ok(backup);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => {
                return Err(anyhow!(
                    "Could not create backup {}: {e}. {} was not changed.",
                    backup.display(),
                    target.display()
                ))
            }
        }
    }
    bail!(
        "Could not create a backup next to {}. The file was not changed.",
        target.display()
    )
}

/// Writes `bytes` to a new file in the same directory and renames it over `target`, so a crash
/// or a full disk leaves either the old file or the new one, never a truncated mix.
fn write_file_atomic(
    target: &Path,
    bytes: &[u8],
    copy_permissions_from: Option<&Path>,
) -> Result<()> {
    use std::io::Write;
    let dir = target
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let name = target
        .file_name()
        .ok_or_else(|| anyhow!("{} has no file name", target.display()))?
        .to_string_lossy()
        .into_owned();
    let tmp = dir.join(format!(
        ".{name}.glyph-tmp-{}",
        uuid::Uuid::new_v4().simple()
    ));

    let result = (|| -> std::io::Result<()> {
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        drop(f);
        if let Some(src) = copy_permissions_from {
            if let Ok(meta) = fs::metadata(src) {
                let _ = fs::set_permissions(&tmp, meta.permissions());
            }
        }
        fs::rename(&tmp, target)
    })();

    result.map_err(|e| {
        let _ = fs::remove_file(&tmp);
        anyhow!(
            "Failed to write MCP config {}: {e}. The existing file was not changed.",
            target.display()
        )
    })
}

fn strip_bom(text: &str) -> &str {
    text.strip_prefix('\u{feff}').unwrap_or(text)
}

// ── JSON-with-comments (JSONC) reading and in-place editing ─────────────────────────────────
//
// VS Code's settings.json, and hand-edited configs in general, contain comments and trailing
// commas. These helpers parse such text and splice one value into it without reformatting the
// rest. Callers verify the result by re-parsing; nothing here is trusted on its own.

struct JsoncMember {
    key: String,
    key_start: usize,
    value_start: usize,
    value_end: usize,
}

struct JsoncObject {
    open: usize,
    close: usize,
    members: Vec<JsoncMember>,
    /// Position of a comma that follows the last member, if any.
    trailing_comma: Option<usize>,
}

fn jsonc_skip_trivia(b: &[u8], mut i: usize) -> Result<usize> {
    loop {
        while i < b.len() && b[i].is_ascii_whitespace() {
            i += 1;
        }
        if b.get(i) == Some(&b'/') && b.get(i + 1) == Some(&b'/') {
            while i < b.len() && b[i] != b'\n' {
                i += 1;
            }
        } else if b.get(i) == Some(&b'/') && b.get(i + 1) == Some(&b'*') {
            i += 2;
            loop {
                if i + 1 >= b.len() {
                    bail!("unterminated block comment");
                }
                if b[i] == b'*' && b[i + 1] == b'/' {
                    i += 2;
                    break;
                }
                i += 1;
            }
        } else {
            return Ok(i);
        }
    }
}

/// `b[i]` must be the opening quote; returns the index just past the closing quote.
fn jsonc_skip_string(b: &[u8], i: usize) -> Result<usize> {
    let mut j = i + 1;
    while j < b.len() {
        match b[j] {
            b'\\' => j += 2,
            b'"' => return Ok(j + 1),
            b'\n' => break,
            _ => j += 1,
        }
    }
    bail!("unterminated string")
}

fn jsonc_skip_value(b: &[u8], i: usize) -> Result<usize> {
    match b.get(i) {
        None => bail!("unexpected end of file"),
        Some(b'{') => Ok(jsonc_scan_object(b, i)?.close + 1),
        Some(b'[') => {
            let mut j = jsonc_skip_trivia(b, i + 1)?;
            loop {
                if b.get(j) == Some(&b']') {
                    return Ok(j + 1);
                }
                j = jsonc_skip_value(b, j)?;
                j = jsonc_skip_trivia(b, j)?;
                match b.get(j) {
                    Some(b',') => j = jsonc_skip_trivia(b, j + 1)?,
                    Some(b']') => return Ok(j + 1),
                    _ => bail!("expected ',' or ']'"),
                }
            }
        }
        Some(b'"') => jsonc_skip_string(b, i),
        Some(_) => {
            let mut j = i;
            while j < b.len()
                && !matches!(b[j], b',' | b']' | b'}' | b'/')
                && !b[j].is_ascii_whitespace()
            {
                j += 1;
            }
            if j == i {
                bail!("unexpected character");
            }
            Ok(j)
        }
    }
}

/// `b[open]` must be `{`.
fn jsonc_scan_object(b: &[u8], open: usize) -> Result<JsoncObject> {
    let mut members = Vec::new();
    let mut trailing_comma = None;
    let mut j = jsonc_skip_trivia(b, open + 1)?;
    loop {
        match b.get(j) {
            Some(b'}') => {
                return Ok(JsoncObject {
                    open,
                    close: j,
                    members,
                    trailing_comma,
                })
            }
            Some(b'"') => {}
            _ => bail!("expected a quoted key or '}}'"),
        }
        let key_start = j;
        let key_end = jsonc_skip_string(b, j)?;
        let key: String =
            serde_json::from_slice(&b[key_start..key_end]).context("invalid object key")?;
        j = jsonc_skip_trivia(b, key_end)?;
        if b.get(j) != Some(&b':') {
            bail!("expected ':' after object key");
        }
        let value_start = jsonc_skip_trivia(b, j + 1)?;
        let value_end = jsonc_skip_value(b, value_start)?;
        members.push(JsoncMember {
            key,
            key_start,
            value_start,
            value_end,
        });
        j = jsonc_skip_trivia(b, value_end)?;
        trailing_comma = None;
        match b.get(j) {
            Some(b',') => {
                trailing_comma = Some(j);
                j = jsonc_skip_trivia(b, j + 1)?;
            }
            Some(b'}') => {}
            _ => bail!("expected ',' or '}}'"),
        }
    }
}

/// Removes comments and trailing commas so the text can be handed to a strict JSON parser.
fn jsonc_to_strict_json(text: &str) -> Result<String> {
    let b = text.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'"' => {
                let end = jsonc_skip_string(b, i)?;
                out.extend_from_slice(&b[i..end]);
                i = end;
            }
            b'/' if matches!(b.get(i + 1), Some(b'/') | Some(b'*')) => {
                i = jsonc_skip_trivia(b, i)?;
                out.push(b' ');
            }
            b',' => {
                let next = jsonc_skip_trivia(b, i + 1)?;
                if !matches!(b.get(next), Some(b'}') | Some(b']')) {
                    out.push(b',');
                }
                i += 1;
            }
            c => {
                out.push(c);
                i += 1;
            }
        }
    }
    String::from_utf8(out).context("invalid UTF-8")
}

fn parse_jsonc_document(text: &str) -> Result<Value> {
    if let Ok(v) = serde_json::from_str::<Value>(text) {
        return Ok(v);
    }
    let strict = jsonc_to_strict_json(text)?;
    Ok(serde_json::from_str::<Value>(&strict)?)
}

/// Leading spaces/tabs of the line that contains byte offset `pos`.
fn line_indent(text: &str, pos: usize) -> &str {
    let line_start = text[..pos].rfind('\n').map_or(0, |n| n + 1);
    let rest = &text[line_start..];
    let end = rest
        .find(|c: char| c != ' ' && c != '\t')
        .unwrap_or(rest.len());
    &rest[..end]
}

fn only_whitespace_before_on_line(text: &str, pos: usize) -> bool {
    let line_start = text[..pos].rfind('\n').map_or(0, |n| n + 1);
    text[line_start..pos].chars().all(|c| c == ' ' || c == '\t')
}

fn detect_indent_unit(text: &str) -> String {
    for line in text.lines() {
        let ws_len = line
            .find(|c: char| c != ' ' && c != '\t')
            .unwrap_or(line.len());
        if ws_len == 0 || ws_len == line.len() {
            continue;
        }
        let ws = &line[..ws_len];
        if ws.starts_with('\t') {
            return "\t".to_string();
        }
        if ws_len <= 8 {
            return ws.to_string();
        }
    }
    "  ".to_string()
}

/// Pretty-prints `value` for insertion at `indent`, using the document's own indent unit and
/// line ending. The first line carries no indent (it follows `"key": `).
fn render_jsonc_value(value: &Value, indent: &str, unit: &str, nl: &str) -> String {
    let pretty = serde_json::to_string_pretty(value).unwrap_or_else(|_| value.to_string());
    let mut out = String::new();
    for (idx, line) in pretty.lines().enumerate() {
        let trimmed = line.trim_start_matches(' ');
        let depth = (line.len() - trimmed.len()) / 2;
        if idx > 0 {
            out.push_str(nl);
            out.push_str(indent);
        }
        for _ in 0..depth {
            out.push_str(unit);
        }
        out.push_str(trimmed);
    }
    out
}

fn jsonc_insert_member(
    text: &str,
    obj: &JsoncObject,
    key: &str,
    value: &Value,
    unit: &str,
    nl: &str,
) -> String {
    let key_json = Value::String(key.to_string()).to_string();
    let mut out = String::with_capacity(text.len() + 256);

    if let (Some(first), Some(last)) = (obj.members.first(), obj.members.last()) {
        let (at, insert) = if only_whitespace_before_on_line(text, first.key_start) {
            let indent = line_indent(text, first.key_start);
            let member = format!(
                "{key_json}: {}",
                render_jsonc_value(value, indent, unit, nl)
            );
            match obj.trailing_comma {
                Some(comma) => (comma + 1, format!("{nl}{indent}{member},")),
                None => (last.value_end, format!(",{nl}{indent}{member}")),
            }
        } else {
            let member = format!("{key_json}: {value}");
            match obj.trailing_comma {
                Some(comma) => (comma + 1, format!(" {member},")),
                None => (last.value_end, format!(", {member}")),
            }
        };
        out.push_str(&text[..at]);
        out.push_str(&insert);
        out.push_str(&text[at..]);
        return out;
    }

    let base = line_indent(text, obj.open);
    let indent = format!("{base}{unit}");
    let member = format!(
        "{key_json}: {}",
        render_jsonc_value(value, &indent, unit, nl)
    );
    if text[obj.open + 1..obj.close].trim().is_empty() {
        out.push_str(&text[..=obj.open]);
        out.push_str(&format!("{nl}{indent}{member}{nl}{base}"));
        out.push_str(&text[obj.close..]);
    } else if only_whitespace_before_on_line(text, obj.close) {
        // The object holds only comments; add the member on its own line above the brace.
        let line_start = text[..obj.close].rfind('\n').map_or(0, |n| n + 1);
        out.push_str(&text[..line_start]);
        out.push_str(&format!("{indent}{member}{nl}"));
        out.push_str(&text[line_start..]);
    } else {
        out.push_str(&text[..obj.close]);
        out.push_str(&format!(" {key_json}: {value} "));
        out.push_str(&text[obj.close..]);
    }
    out
}

/// Returns `text` with the value at `path` (object keys from the root) set to `value`, creating
/// missing intermediate objects. Everything outside the touched member is copied byte for byte.
fn jsonc_set_path(text: &str, path: &[&str], value: &Value) -> Result<String> {
    let b = text.as_bytes();
    let root_at = jsonc_skip_trivia(b, 0)?;
    if b.get(root_at) != Some(&b'{') {
        bail!("the top-level value is not an object");
    }
    let unit = detect_indent_unit(text);
    let nl = if text.contains("\r\n") { "\r\n" } else { "\n" };

    let mut obj = jsonc_scan_object(b, root_at)?;
    for (idx, key) in path.iter().enumerate() {
        let is_last = idx + 1 == path.len();
        // Duplicate keys: JSON parsers keep the last one, so that is the one to edit.
        let found = obj.members.iter().rev().find(|m| m.key == *key);
        match found {
            Some(member) if is_last => {
                let indent = line_indent(text, member.key_start);
                let rendered = if only_whitespace_before_on_line(text, member.key_start) {
                    render_jsonc_value(value, indent, &unit, nl)
                } else {
                    value.to_string()
                };
                let mut out = String::with_capacity(text.len() + rendered.len());
                out.push_str(&text[..member.value_start]);
                out.push_str(&rendered);
                out.push_str(&text[member.value_end..]);
                return Ok(out);
            }
            Some(member) => {
                let value_start = member.value_start;
                if b.get(value_start) != Some(&b'{') {
                    bail!("'{key}' is not an object");
                }
                obj = jsonc_scan_object(b, value_start)?;
            }
            None => {
                let mut nested = value.clone();
                for outer in path[idx + 1..].iter().rev() {
                    let mut map = Map::new();
                    map.insert((*outer).to_string(), nested);
                    nested = Value::Object(map);
                }
                return Ok(jsonc_insert_member(text, &obj, key, &nested, &unit, nl));
            }
        }
    }
    bail!("empty key path")
}

fn mcp_entry_value(format: McpConfigFormat, cmd: &str) -> Value {
    match format {
        McpConfigFormat::VsCode => json!({
            "type": "stdio",
            "command": cmd,
            "args": []
        }),
        McpConfigFormat::McpServers | McpConfigFormat::Custom => json!({
            "command": cmd,
            "args": []
        }),
    }
}

/// Object keys from the document root down to and including `glyph_mcp`.
fn mcp_entry_key_path(format: McpConfigFormat, custom_key: Option<&str>) -> Vec<String> {
    let mut path: Vec<String> = match format {
        McpConfigFormat::VsCode => vec!["mcp".to_string(), "servers".to_string()],
        McpConfigFormat::McpServers => vec!["mcpServers".to_string()],
        McpConfigFormat::Custom => custom_key
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("mcpServers")
            .split('.')
            .filter(|p| !p.is_empty())
            .map(str::to_string)
            .collect(),
    };
    path.push("glyph_mcp".to_string());
    path
}

fn merge_mcp_entry(
    root: &mut Value,
    format: McpConfigFormat,
    custom_key: Option<&str>,
    cmd: &str,
) -> Result<()> {
    let entry = mcp_entry_value(format, cmd);

    let obj = root
        .as_object_mut()
        .ok_or_else(|| anyhow!("Root JSON config must be an object"))?;

    match format {
        McpConfigFormat::VsCode => {
            let mcp = obj
                .entry("mcp")
                .or_insert_with(|| Value::Object(Map::new()))
                .as_object_mut()
                .ok_or_else(|| anyhow!("'mcp' key is not an object"))?;
            let servers = mcp
                .entry("servers")
                .or_insert_with(|| Value::Object(Map::new()))
                .as_object_mut()
                .ok_or_else(|| anyhow!("'mcp.servers' key is not an object"))?;
            servers.insert("glyph_mcp".to_string(), entry);
        }
        McpConfigFormat::Custom => {
            let key_path = custom_key
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("mcpServers");
            let mut cursor = obj;
            for part in key_path.split('.').filter(|p| !p.is_empty()) {
                cursor = cursor
                    .entry(part)
                    .or_insert_with(|| Value::Object(Map::new()))
                    .as_object_mut()
                    .ok_or_else(|| anyhow!("'{part}' is not an object in JSON config"))?;
            }
            cursor.insert("glyph_mcp".to_string(), entry);
        }
        McpConfigFormat::McpServers => {
            let servers = obj
                .entry("mcpServers")
                .or_insert_with(|| Value::Object(Map::new()))
                .as_object_mut()
                .ok_or_else(|| anyhow!("'mcpServers' key is not an object"))?;
            servers.insert("glyph_mcp".to_string(), entry);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    #[test]
    fn merges_existing_config_for_all_formats() {
        let dir = std::env::temp_dir().join(format!("glyph_mcp_cfg_{}", Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();

        let p1 = dir.join("claude.json");
        fs::write(&p1, r#"{"mcpServers":{"other":{"command":"foo"}}}"#).unwrap();
        write_mcp_config_at(
            &p1,
            McpConfigFormat::McpServers,
            None,
            Path::new("C:\\bin\\glyph-mcp.exe"),
        )
        .unwrap();
        let v1: Value = serde_json::from_str(&fs::read_to_string(&p1).unwrap()).unwrap();
        assert_eq!(v1["mcpServers"]["other"]["command"], "foo");
        assert_eq!(
            v1["mcpServers"]["glyph_mcp"]["command"],
            "C:/bin/glyph-mcp.exe"
        );
        assert_eq!(
            detect_client_status(&p1, McpConfigFormat::McpServers),
            McpClientStatus::Configured
        );

        let p2 = dir.join("vscode.json");
        write_mcp_config_at(
            &p2,
            McpConfigFormat::VsCode,
            None,
            Path::new("/usr/local/bin/glyph-mcp"),
        )
        .unwrap();
        let v2: Value = serde_json::from_str(&fs::read_to_string(&p2).unwrap()).unwrap();
        assert_eq!(v2["mcp"]["servers"]["glyph_mcp"]["type"], "stdio");

        let p3 = dir.join("custom.json");
        write_mcp_config_at(
            &p3,
            McpConfigFormat::Custom,
            Some("aiTool.mcpServers"),
            Path::new("/opt/glyph-mcp"),
        )
        .unwrap();
        let v3: Value = serde_json::from_str(&fs::read_to_string(&p3).unwrap()).unwrap();
        assert_eq!(
            v3["aiTool"]["mcpServers"]["glyph_mcp"]["command"],
            "/opt/glyph-mcp"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn detects_and_migrates_legacy_electron_mcp_configs() {
        let dir = std::env::temp_dir().join(format!("glyph_mcp_mig_{}", Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();

        let fake_bin = dir.join(if cfg!(windows) {
            "glyph-mcp.exe"
        } else {
            "glyph-mcp"
        });
        fs::write(&fake_bin, b"stub").unwrap();

        let legacy_entry = json!({
            "command": "node",
            "args": ["C:\\Users\\Test\\AppData\\Local\\Programs\\Glyph\\resources\\mcp.js"]
        });
        assert!(is_legacy_electron_mcp_entry(&legacy_entry));

        let rust_entry = json!({
            "command": "C:/Users/Test/AppData/Local/Programs/Glyph/glyph-mcp.exe",
            "args": []
        });
        assert!(!is_legacy_electron_mcp_entry(&rust_entry));

        let legacy_cfg = dir.join("antigravity.json");
        fs::write(
            &legacy_cfg,
            serde_json::to_string_pretty(&json!({
                "mcpServers": {
                    "glyph_mcp": legacy_entry,
                    "other": { "command": "npx", "args": ["-y", "foo"] }
                }
            }))
            .unwrap(),
        )
        .unwrap();
        assert_eq!(
            detect_client_status(&legacy_cfg, McpConfigFormat::McpServers),
            McpClientStatus::LegacyOutdated
        );

        let migrated =
            migrate_legacy_config_at(&legacy_cfg, McpConfigFormat::McpServers, &fake_bin).unwrap();
        assert!(migrated);
        assert_eq!(
            detect_client_status(&legacy_cfg, McpConfigFormat::McpServers),
            McpClientStatus::Configured
        );

        let parsed: Value =
            serde_json::from_str(&fs::read_to_string(&legacy_cfg).unwrap()).unwrap();
        assert_eq!(parsed["mcpServers"]["other"]["command"], "npx");
        assert_eq!(
            parsed["mcpServers"]["glyph_mcp"]["command"],
            fake_bin.to_string_lossy().replace('\\', "/")
        );

        // Second migration call is a no-op once already upgraded to Rust binary
        assert!(
            !migrate_legacy_config_at(&legacy_cfg, McpConfigFormat::McpServers, &fake_bin).unwrap()
        );

        // Dev src/mcp/index.js variant in VS Code format also detected
        let vs_cfg = dir.join("settings.json");
        fs::write(
            &vs_cfg,
            serde_json::to_string_pretty(&json!({
                "mcp": {
                    "servers": {
                        "glyph_mcp": {
                            "type": "stdio",
                            "command": "C:\\Program Files\\nodejs\\node.exe",
                            "args": ["/repo/src/mcp/index.js"]
                        }
                    }
                }
            }))
            .unwrap(),
        )
        .unwrap();
        assert_eq!(
            detect_client_status(&vs_cfg, McpConfigFormat::VsCode),
            McpClientStatus::LegacyOutdated
        );
        assert!(migrate_legacy_config_at(&vs_cfg, McpConfigFormat::VsCode, &fake_bin).unwrap());
        assert_eq!(
            detect_client_status(&vs_cfg, McpConfigFormat::VsCode),
            McpClientStatus::Configured
        );

        let _ = fs::remove_dir_all(&dir);
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("glyph_mcp_{tag}_{}", Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn entries(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    fn backups(dir: &Path) -> Vec<PathBuf> {
        entries(dir)
            .into_iter()
            .filter(|n| n.contains(MCP_CONFIG_BACKUP_MARKER))
            .map(|n| dir.join(n))
            .collect()
    }

    #[test]
    fn vscode_settings_with_comments_keep_everything_and_get_a_backup() {
        let dir = temp_dir("jsonc");
        let cfg = dir.join("settings.json");
        let original = "{\n    // Editor preferences\n    \"editor.fontSize\": 14, // inline note\n    \"files.exclude\": { \"**/.git\": true, },\n    /* keep me */\n    \"zeta.first\": [1, 2, 3,],\n    \"alpha.second\": \"x\",\n}\n";
        fs::write(&cfg, original).unwrap();

        write_mcp_config_at(
            &cfg,
            McpConfigFormat::VsCode,
            None,
            Path::new("/opt/glyph-mcp"),
        )
        .unwrap();

        let after = fs::read_to_string(&cfg).unwrap();
        // Every original line is still there, in the original order.
        let mut cursor = 0;
        for line in original.lines().filter(|l| l.trim() != "}") {
            let at = after[cursor..]
                .find(line)
                .unwrap_or_else(|| panic!("line lost or reordered: {line:?}\n{after}"));
            cursor += at + line.len();
        }
        assert!(after.find("zeta.first").unwrap() < after.find("alpha.second").unwrap());

        let parsed = parse_jsonc_document(&after).unwrap();
        assert_eq!(parsed["editor.fontSize"], 14);
        assert_eq!(parsed["files.exclude"]["**/.git"], true);
        assert_eq!(parsed["zeta.first"], json!([1, 2, 3]));
        assert_eq!(parsed["mcp"]["servers"]["glyph_mcp"]["type"], "stdio");
        assert_eq!(
            parsed["mcp"]["servers"]["glyph_mcp"]["command"],
            "/opt/glyph-mcp"
        );
        assert_eq!(
            detect_client_status(&cfg, McpConfigFormat::VsCode),
            McpClientStatus::Configured
        );

        let baks = backups(&dir);
        assert_eq!(baks.len(), 1, "{:?}", entries(&dir));
        assert_eq!(fs::read(&baks[0]).unwrap(), original.as_bytes());

        // Re-applying the same entry changes nothing and writes no second backup.
        write_mcp_config_at(
            &cfg,
            McpConfigFormat::VsCode,
            None,
            Path::new("/opt/glyph-mcp"),
        )
        .unwrap();
        assert_eq!(fs::read_to_string(&cfg).unwrap(), after);
        assert_eq!(backups(&dir).len(), 1);

        // A new binary path replaces only the entry.
        write_mcp_config_at(
            &cfg,
            McpConfigFormat::VsCode,
            None,
            Path::new("/usr/bin/glyph-mcp"),
        )
        .unwrap();
        let replaced = fs::read_to_string(&cfg).unwrap();
        assert!(replaced.contains("// Editor preferences"));
        assert!(replaced.contains("/* keep me */"));
        let parsed = parse_jsonc_document(&replaced).unwrap();
        assert_eq!(
            parsed["mcp"]["servers"]["glyph_mcp"]["command"],
            "/usr/bin/glyph-mcp"
        );
        assert_eq!(parsed["alpha.second"], "x");
        assert_eq!(backups(&dir).len(), 2);
        // No temp files are left behind.
        assert!(entries(&dir).iter().all(|n| !n.contains(".glyph-tmp-")));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn malformed_config_is_refused_and_left_byte_identical() {
        let dir = temp_dir("bad");
        for (name, body) in [
            (
                "truncated.json",
                "{\"mcpServers\": {\"other\": {\"command\": \"foo\"}",
            ),
            ("garbage.json", "this is not json at all"),
            ("array_root.json", "[1, 2, 3]"),
            (
                "string_servers.json",
                "{\"mcpServers\": \"oops\", \"keep\": true}",
            ),
            ("open_comment.json", "{ /* never closed \n \"a\": 1 }"),
        ] {
            let cfg = dir.join(name);
            fs::write(&cfg, body).unwrap();
            let err = write_mcp_config_at(
                &cfg,
                McpConfigFormat::McpServers,
                None,
                Path::new("/opt/glyph-mcp"),
            )
            .unwrap_err()
            .to_string();
            assert!(err.contains("unchanged"), "{name}: {err}");
            assert_eq!(fs::read(&cfg).unwrap(), body.as_bytes(), "{name}");
        }
        assert!(backups(&dir).is_empty());
        assert_eq!(entries(&dir).len(), 5, "{:?}", entries(&dir));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn unreadable_config_is_refused_and_left_byte_identical() {
        let dir = temp_dir("unreadable");

        // Not text: decoding fails, which must not be treated as an empty config.
        let binary = dir.join("binary.json");
        let bytes: Vec<u8> = vec![0xff, 0xfe, b'{', 0x00, b'}', 0x00, 0xc3, 0x28];
        fs::write(&binary, &bytes).unwrap();
        let err = write_mcp_config_at(
            &binary,
            McpConfigFormat::McpServers,
            None,
            Path::new("/opt/glyph-mcp"),
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("unchanged"), "{err}");
        assert_eq!(fs::read(&binary).unwrap(), bytes);

        // A path that exists but cannot be read as a file.
        let as_dir = dir.join("is_a_directory.json");
        fs::create_dir_all(&as_dir).unwrap();
        fs::write(as_dir.join("inner.txt"), b"keep").unwrap();
        let err = write_mcp_config_at(
            &as_dir,
            McpConfigFormat::McpServers,
            None,
            Path::new("/opt/glyph-mcp"),
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("not changed"), "{err}");
        assert!(as_dir.is_dir());
        assert_eq!(fs::read(as_dir.join("inner.txt")).unwrap(), b"keep");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let locked = dir.join("locked.json");
            let body = b"{\"mcpServers\": {\"other\": {\"command\": \"foo\"}}}";
            fs::write(&locked, body).unwrap();
            fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
            // Root ignores file modes, so only assert when the read really is denied.
            if fs::read(&locked).is_err() {
                let err = write_mcp_config_at(
                    &locked,
                    McpConfigFormat::McpServers,
                    None,
                    Path::new("/opt/glyph-mcp"),
                )
                .unwrap_err()
                .to_string();
                assert!(err.contains("not changed"), "{err}");
            }
            fs::set_permissions(&locked, fs::Permissions::from_mode(0o600)).unwrap();
            assert_eq!(fs::read(&locked).unwrap(), body);
        }

        assert!(backups(&dir).is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn strict_json_keeps_key_order_bom_and_line_endings() {
        let dir = temp_dir("order");
        let cfg = dir.join("claude.json");
        let original = "\u{feff}{\r\n  \"zzz_first\": {\"n\": 1.50},\r\n  \"mcpServers\": {\r\n    \"other\": {\r\n      \"command\": \"npx\"\r\n    }\r\n  },\r\n  \"aaa_last\": null\r\n}\r\n";
        fs::write(&cfg, original).unwrap();
        write_mcp_config_at(
            &cfg,
            McpConfigFormat::McpServers,
            None,
            Path::new("C:\\bin\\glyph-mcp.exe"),
        )
        .unwrap();

        let after = fs::read_to_string(&cfg).unwrap();
        assert!(after.starts_with('\u{feff}'));
        assert!(
            !after.replace("\r\n", "").contains('\n'),
            "mixed line endings: {after:?}"
        );
        assert!(after.contains("\"n\": 1.50"), "number text was reformatted");
        let z = after.find("zzz_first").unwrap();
        let m = after.find("mcpServers").unwrap();
        let a = after.find("aaa_last").unwrap();
        assert!(z < m && m < a);
        let v: Value = serde_json::from_str(strip_bom(&after)).unwrap();
        assert_eq!(v["mcpServers"]["other"]["command"], "npx");
        assert_eq!(
            v["mcpServers"]["glyph_mcp"]["command"],
            "C:/bin/glyph-mcp.exe"
        );
        assert_eq!(v["aaa_last"], Value::Null);
        assert_eq!(fs::read(&backups(&dir)[0]).unwrap(), original.as_bytes());
        assert_eq!(
            detect_client_status(&cfg, McpConfigFormat::McpServers),
            McpClientStatus::Configured
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn inserts_into_empty_and_comment_only_objects_and_custom_paths() {
        let dir = temp_dir("shapes");
        for (name, body) in [
            ("empty.json", "{}"),
            ("empty_ws.json", "{\n}\n"),
            ("blank.json", "  \n"),
            ("comment_only.json", "{\n  // nothing here yet\n}\n"),
            (
                "empty_servers.json",
                "{\n\t\"mcpServers\": {},\n\t\"x\": 1\n}\n",
            ),
            ("nested_partial.json", "{ \"aiTool\": { \"other\": 1 } }"),
        ] {
            let cfg = dir.join(name);
            fs::write(&cfg, body).unwrap();
            write_mcp_config_at(
                &cfg,
                McpConfigFormat::Custom,
                Some("aiTool.mcpServers"),
                Path::new("/opt/glyph-mcp"),
            )
            .unwrap();
            let after = fs::read_to_string(&cfg).unwrap();
            let v = parse_jsonc_document(&after).unwrap_or_else(|e| panic!("{name}: {e}\n{after}"));
            assert_eq!(
                v["aiTool"]["mcpServers"]["glyph_mcp"]["command"], "/opt/glyph-mcp",
                "{name}: {after}"
            );
            if name == "comment_only.json" {
                assert!(after.contains("// nothing here yet"));
            }
            if name == "empty_servers.json" {
                assert_eq!(v["x"], 1);
                assert!(v["mcpServers"].as_object().unwrap().is_empty());
            }
            if name == "nested_partial.json" {
                assert_eq!(v["aiTool"]["other"], 1);
            }
        }
        let _ = fs::remove_dir_all(&dir);
    }
}
