use crate::models::{AuthMethod, ServerConfigInput, ServerSummary};
use crate::vault::VaultManager;
use directories::BaseDirs;
use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};

pub fn default_ssh_config_path() -> Option<PathBuf> {
    if let Some(base) = BaseDirs::new() {
        return Some(base.home_dir().join(".ssh").join("config"));
    }
    std::env::var("HOME")
        .or_else(|_| std::env::var("USERPROFILE"))
        .ok()
        .map(|h| PathBuf::from(h).join(".ssh").join("config"))
}

/// Tag prefix that carries an unresolved OpenSSH `ProxyJump` alias on an imported entry, e.g.
/// `proxyjump:bastion`. [`add_imported_servers`] turns it into a real jump-host link.
pub const PROXY_JUMP_TAG_PREFIX: &str = "proxyjump:";

/// OpenSSH stops following nested `Include` directives at this depth.
const SSH_INCLUDE_MAX_DEPTH: usize = 16;

// ── Text decoding ───────────────────────────────────────────────────────────────────────────

/// Decodes a text file picked by the user. `regedit` and `reg export` write UTF-16LE with a
/// byte-order mark, Excel writes UTF-8 with one, and old `REGEDIT4` exports use the ANSI code
/// page; reading such files as plain UTF-8 either fails or leaves a stray U+FEFF in front.
pub fn decode_text_bytes(bytes: &[u8]) -> String {
    fn utf16(bytes: &[u8], big_endian: bool) -> String {
        let units = bytes.as_chunks::<2>().0.iter().map(|pair| {
            if big_endian {
                u16::from_be_bytes(*pair)
            } else {
                u16::from_le_bytes(*pair)
            }
        });
        char::decode_utf16(units)
            .map(|r| r.unwrap_or(char::REPLACEMENT_CHARACTER))
            .collect()
    }

    if let Some(rest) = bytes.strip_prefix(&[0xFF, 0xFE]) {
        return utf16(rest, false);
    }
    if let Some(rest) = bytes.strip_prefix(&[0xFE, 0xFF]) {
        return utf16(rest, true);
    }
    if let Some(rest) = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]) {
        return String::from_utf8_lossy(rest).into_owned();
    }
    if let Ok(text) = std::str::from_utf8(bytes) {
        // ASCII text stored as UTF-16LE without a mark is valid UTF-8 full of NULs.
        if bytes.len() >= 4 && bytes.len().is_multiple_of(2) && bytes[1] == 0 && bytes[3] == 0 {
            return utf16(bytes, false);
        }
        return text.to_string();
    }
    if bytes.len() >= 4 && bytes.len().is_multiple_of(2) && bytes[1] == 0 && bytes[3] == 0 {
        return utf16(bytes, false);
    }
    // Legacy single-byte export: map bytes to the Latin-1 range rather than dropping them.
    bytes.iter().map(|&b| b as char).collect()
}

fn strip_bom(text: &str) -> &str {
    text.strip_prefix('\u{feff}').unwrap_or(text)
}

/// Login name of the local user, which is what OpenSSH uses when a host has no `User`.
fn local_login_name() -> String {
    ["USER", "LOGNAME", "USERNAME"]
        .iter()
        .filter_map(|k| std::env::var(k).ok())
        .map(|v| v.trim().to_string())
        .find(|v| !v.is_empty())
        .unwrap_or_default()
}

// ── OpenSSH config ──────────────────────────────────────────────────────────────────────────

#[derive(Clone, Debug)]
enum SshCond {
    /// `Host` patterns, possibly negated with a leading `!`.
    Host(Vec<String>),
    /// `Match` criteria this importer can evaluate: `all`, `host`, `originalhost`.
    Match(Vec<(String, Vec<String>)>),
    /// A `Match` block that depends on something only a live ssh client knows (`exec`, `user`,
    /// `canonical`, ...). Its directives apply to no imported host.
    Never,
}

struct SshSection {
    conds: Vec<SshCond>,
    directives: Vec<(String, Vec<String>)>,
}

#[derive(Default)]
struct SshResolved {
    hostname: Option<String>,
    user: Option<String>,
    port: Option<u16>,
    identity_file: Option<String>,
    forward_agent: Option<bool>,
    keepalive_secs: Option<u16>,
    proxy_jump: Option<String>,
}

/// Splits one config line into its lowercased keyword and arguments. Arguments may be quoted;
/// a `#` starts a comment only at the start of the line or of an argument, so values such as
/// `pass#word` survive.
fn split_ssh_config_line(raw: &str) -> Option<(String, Vec<String>)> {
    let line = raw.trim();
    if line.is_empty() || line.starts_with('#') {
        return None;
    }
    let key_end = line
        .find(|c: char| c.is_whitespace() || c == '=')
        .unwrap_or(line.len());
    let key = line[..key_end].to_ascii_lowercase();
    let mut rest = line[key_end..].trim_start();
    if let Some(after_eq) = rest.strip_prefix('=') {
        rest = after_eq.trim_start();
    }

    let mut args = Vec::new();
    let mut chars = rest.chars().peekable();
    loop {
        while chars.peek().is_some_and(|c| c.is_whitespace()) {
            chars.next();
        }
        let Some(&first) = chars.peek() else { break };
        if first == '#' {
            break;
        }
        let mut arg = String::new();
        if first == '"' {
            chars.next();
            while let Some(c) = chars.next() {
                match c {
                    '"' => break,
                    '\\' if matches!(chars.peek().copied(), Some('"' | '\\' | '\'')) => {
                        arg.push(chars.next().unwrap_or('\\'));
                    }
                    other => arg.push(other),
                }
            }
        } else {
            while let Some(&c) = chars.peek() {
                if c.is_whitespace() {
                    break;
                }
                arg.push(c);
                chars.next();
            }
        }
        args.push(arg);
    }
    if key.is_empty() || args.is_empty() {
        return None;
    }
    Some((key, args))
}

/// OpenSSH wildcard match: `*` is any run of characters, `?` exactly one.
fn ssh_wildcard_match(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star: Option<(usize, usize)> = None;
    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = Some((pi, ti));
            pi += 1;
        } else if let Some((sp, st)) = star {
            pi = sp + 1;
            ti = st + 1;
            star = Some((sp, st + 1));
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

/// A pattern list matches when at least one positive pattern matches and no negated one does.
fn ssh_pattern_list_matches<'a>(patterns: impl IntoIterator<Item = &'a str>, text: &str) -> bool {
    let mut matched = false;
    for pat in patterns {
        if let Some(negated) = pat.strip_prefix('!') {
            if ssh_wildcard_match(negated, text) {
                return false;
            }
        } else if ssh_wildcard_match(pat, text) {
            matched = true;
        }
    }
    matched
}

fn is_concrete_host_pattern(pat: &str) -> bool {
    !pat.is_empty() && !pat.contains('*') && !pat.contains('?') && !pat.starts_with('!')
}

fn parse_match_criteria(args: &[String]) -> SshCond {
    let mut criteria = Vec::new();
    let mut iter = args.iter();
    while let Some(word) = iter.next() {
        match word.to_ascii_lowercase().as_str() {
            "all" => criteria.push(("all".to_string(), Vec::new())),
            kind @ ("host" | "originalhost") => {
                let Some(list) = iter.next() else {
                    return SshCond::Never;
                };
                let patterns = list
                    .split(',')
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect();
                criteria.push((kind.to_string(), patterns));
            }
            _ => return SshCond::Never,
        }
    }
    if criteria.is_empty() {
        SshCond::Never
    } else {
        SshCond::Match(criteria)
    }
}

fn expand_include_paths(arg: &str, base_dir: Option<&Path>) -> Vec<PathBuf> {
    let expanded = PathBuf::from(expand_tilde(arg));
    let full = if expanded.is_absolute() {
        expanded
    } else if let Some(base) = base_dir {
        base.join(expanded)
    } else {
        return Vec::new();
    };

    let mut current: Vec<PathBuf> = vec![PathBuf::new()];
    for comp in full.components() {
        match comp {
            Component::Normal(name) => {
                let name = name.to_string_lossy();
                if name.contains('*') || name.contains('?') {
                    let mut next = Vec::new();
                    for dir in &current {
                        let Ok(read) = std::fs::read_dir(dir) else {
                            continue;
                        };
                        let mut hits: Vec<PathBuf> = read
                            .flatten()
                            .filter(|e| {
                                let entry = e.file_name();
                                let entry = entry.to_string_lossy();
                                // Like a shell glob, `*` does not match hidden files.
                                (name.starts_with('.') || !entry.starts_with('.'))
                                    && ssh_wildcard_match(&name, &entry)
                            })
                            .map(|e| e.path())
                            .collect();
                        hits.sort();
                        next.extend(hits);
                    }
                    current = next;
                } else {
                    for dir in &mut current {
                        dir.push(&*name);
                    }
                }
            }
            other => {
                for dir in &mut current {
                    dir.push(other.as_os_str());
                }
            }
        }
    }
    current.into_iter().filter(|p| p.is_file()).collect()
}

fn collect_ssh_sections(
    content: &str,
    base_dir: Option<&Path>,
    outer: &[SshCond],
    depth: usize,
    sections: &mut Vec<SshSection>,
    aliases: &mut Vec<String>,
) {
    let mut current_conds: Vec<SshCond> = outer.to_vec();
    sections.push(SshSection {
        conds: current_conds.clone(),
        directives: Vec::new(),
    });

    for raw_line in strip_bom(content).lines() {
        let Some((key, args)) = split_ssh_config_line(raw_line) else {
            continue;
        };
        match key.as_str() {
            "host" => {
                for pat in &args {
                    if is_concrete_host_pattern(pat) && !aliases.contains(pat) {
                        aliases.push(pat.clone());
                    }
                }
                current_conds = outer.to_vec();
                current_conds.push(SshCond::Host(args));
                sections.push(SshSection {
                    conds: current_conds.clone(),
                    directives: Vec::new(),
                });
            }
            "match" => {
                current_conds = outer.to_vec();
                current_conds.push(parse_match_criteria(&args));
                sections.push(SshSection {
                    conds: current_conds.clone(),
                    directives: Vec::new(),
                });
            }
            "include" => {
                if depth >= SSH_INCLUDE_MAX_DEPTH {
                    continue;
                }
                for arg in &args {
                    for path in expand_include_paths(arg, base_dir) {
                        let Ok(bytes) = std::fs::read(&path) else {
                            continue;
                        };
                        let text = decode_text_bytes(&bytes);
                        // Included files are subject to the block that includes them.
                        collect_ssh_sections(
                            &text,
                            base_dir,
                            &current_conds,
                            depth + 1,
                            sections,
                            aliases,
                        );
                    }
                }
                // Directives after the Include belong to the including block again.
                sections.push(SshSection {
                    conds: current_conds.clone(),
                    directives: Vec::new(),
                });
            }
            _ => {
                if let Some(section) = sections.last_mut() {
                    section.directives.push((key, args));
                }
            }
        }
    }
}

fn ssh_cond_holds(cond: &SshCond, alias: &str, resolved: &SshResolved) -> bool {
    match cond {
        SshCond::Host(patterns) => {
            ssh_pattern_list_matches(patterns.iter().map(String::as_str), alias)
        }
        SshCond::Match(criteria) => criteria.iter().all(|(kind, patterns)| match kind.as_str() {
            "all" => true,
            "originalhost" => ssh_pattern_list_matches(patterns.iter().map(String::as_str), alias),
            // `Match host` sees the host name as resolved so far, like ssh does.
            "host" => ssh_pattern_list_matches(
                patterns.iter().map(String::as_str),
                resolved.hostname.as_deref().unwrap_or(alias),
            ),
            _ => false,
        }),
        SshCond::Never => false,
    }
}

/// Walks every block in file order and keeps the first value obtained for each option, which
/// is how ssh itself resolves a host.
fn resolve_ssh_host(alias: &str, sections: &[SshSection]) -> SshResolved {
    let mut out = SshResolved::default();
    for section in sections {
        if !section.conds.iter().all(|c| ssh_cond_holds(c, alias, &out)) {
            continue;
        }
        for (key, args) in &section.directives {
            let Some(val) = args.first() else { continue };
            match key.as_str() {
                "hostname" if out.hostname.is_none() => {
                    out.hostname = Some(
                        val.replace("%%", "\u{0}")
                            .replace("%h", alias)
                            .replace('\u{0}', "%"),
                    );
                }
                "user" if out.user.is_none() => out.user = Some(val.clone()),
                "port" if out.port.is_none() => {
                    if let Ok(p) = val.parse::<u16>() {
                        if p > 0 {
                            out.port = Some(p);
                        }
                    }
                }
                "identityfile" if out.identity_file.is_none() => {
                    if !val.eq_ignore_ascii_case("none") {
                        out.identity_file = Some(expand_tilde(val));
                    }
                }
                "forwardagent" if out.forward_agent.is_none() => {
                    out.forward_agent =
                        Some(val.eq_ignore_ascii_case("yes") || val.eq_ignore_ascii_case("true"));
                }
                "serveraliveinterval" if out.keepalive_secs.is_none() => {
                    if let Ok(sec) = val.parse::<u16>() {
                        out.keepalive_secs = Some(sec);
                    }
                }
                "proxyjump" if out.proxy_jump.is_none() => out.proxy_jump = Some(val.clone()),
                _ => {}
            }
        }
    }
    out
}

/// The alias of the host that connects directly to the target: the last hop of a `ProxyJump`
/// list, without any `user@` prefix or `:port` suffix.
fn proxy_jump_alias(spec: &str) -> Option<String> {
    let last = spec.rsplit(',').next()?.trim();
    if last.is_empty() || last.eq_ignore_ascii_case("none") {
        return None;
    }
    let without_scheme = last.strip_prefix("ssh://").unwrap_or(last);
    let without_user = without_scheme.rsplit('@').next().unwrap_or(without_scheme);
    let host = if let Some(bracketed) = without_user.strip_prefix('[') {
        bracketed.split(']').next().unwrap_or(bracketed)
    } else if without_user.matches(':').count() == 1 {
        without_user.split(':').next().unwrap_or(without_user)
    } else {
        without_user
    };
    (!host.is_empty()).then(|| host.to_string())
}

fn parse_ssh_config_inner(
    content: &str,
    base_dir: Option<&Path>,
    default_user: &str,
) -> Vec<ServerConfigInput> {
    parse_ssh_config_entries(content, base_dir, default_user)
        .into_iter()
        .map(|(entry, _)| entry)
        .collect()
}

/// Like [`parse_ssh_config_inner`], paired with whether the entry's username was defaulted
/// (the config gave no `User` for it).
fn parse_ssh_config_entries(
    content: &str,
    base_dir: Option<&Path>,
    default_user: &str,
) -> Vec<(ServerConfigInput, bool)> {
    let mut sections = Vec::new();
    let mut aliases = Vec::new();
    collect_ssh_sections(content, base_dir, &[], 0, &mut sections, &mut aliases);

    aliases
        .iter()
        .map(|alias| {
            let r = resolve_ssh_host(alias, &sections);
            let key_path = r.identity_file.unwrap_or_default();
            let mut tags = vec!["ssh-config".to_string()];
            if let Some(jump) = r.proxy_jump.as_deref().and_then(proxy_jump_alias) {
                tags.push(format!("{PROXY_JUMP_TAG_PREFIX}{jump}"));
            }
            let user_defaulted = r.user.is_none();
            let entry = ServerConfigInput {
                name: alias.clone(),
                host: r.hostname.unwrap_or_else(|| alias.clone()),
                username: r.user.unwrap_or_else(|| default_user.to_string()),
                port: r.port.unwrap_or(22),
                auth_method: if key_path.is_empty() {
                    AuthMethod::Agent
                } else {
                    AuthMethod::KeyFile
                },
                private_key_path: key_path,
                forward_agent: r.forward_agent.unwrap_or(false),
                keepalive_secs: r.keepalive_secs.unwrap_or(15),
                tags,
                ..Default::default()
            };
            (entry, user_defaulted)
        })
        .collect()
}

/// Parses an OpenSSH client config into Glyph `ServerConfigInput` items, one per concrete
/// `Host` alias (aliases with wildcards are patterns, not hosts).
///
/// Each alias is resolved the way ssh resolves it: every `Host` block whose patterns match
/// (including `*`, `?` and `!negated` patterns) contributes, the first value obtained for an
/// option wins, and `Include` files are read (relative paths from `~/.ssh`). `Match all`,
/// `Match host` and `Match originalhost` blocks are applied; other `Match` blocks depend on a
/// live connection and are skipped rather than being applied to the preceding `Host`. A host
/// without `User` gets the local login name. `ProxyJump` is carried as a
/// [`PROXY_JUMP_TAG_PREFIX`] tag for [`add_imported_servers`] to link.
pub fn parse_ssh_config(content: &str) -> Vec<ServerConfigInput> {
    let base = default_ssh_config_path().and_then(|p| p.parent().map(Path::to_path_buf));
    parse_ssh_config_inner(content, base.as_deref(), &local_login_name())
}

/// Reads and parses an OpenSSH config file. Relative `Include` paths are resolved from the
/// directory that contains `path`.
pub fn parse_ssh_config_file(path: &Path) -> std::io::Result<Vec<ServerConfigInput>> {
    Ok(parse_ssh_config_file_with_user_origin(path)?
        .into_iter()
        .map(|(entry, _)| entry)
        .collect())
}

/// Like [`parse_ssh_config_file`], with each entry paired with `true` when the config gave no
/// `User` for it and the username is the local login name. Earlier versions stored `root` for
/// such hosts, so a duplicate check should not rely on the username of these entries.
pub fn parse_ssh_config_file_with_user_origin(
    path: &Path,
) -> std::io::Result<Vec<(ServerConfigInput, bool)>> {
    let bytes = std::fs::read(path)?;
    let text = decode_text_bytes(&bytes);
    let base = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(Path::to_path_buf)
        .or_else(|| default_ssh_config_path().and_then(|p| p.parent().map(Path::to_path_buf)));
    Ok(parse_ssh_config_entries(
        &text,
        base.as_deref(),
        &local_login_name(),
    ))
}

/// Adds imported entries to the vault and resolves their [`PROXY_JUMP_TAG_PREFIX`] tags: a jump
/// alias that names another entry of the same batch, or a server already in the vault, becomes
/// that server's id in `proxy_jump_id` and the tag is dropped. An alias that cannot be resolved
/// stays visible as a tag, so the missing jump host is not silently forgotten.
pub fn add_imported_servers(
    vault: &mut VaultManager,
    items: Vec<ServerConfigInput>,
) -> anyhow::Result<usize> {
    fn display_name(item: &ServerConfigInput) -> String {
        if item.name.trim().is_empty() {
            item.host.trim().to_string()
        } else {
            item.name.trim().to_string()
        }
    }

    struct Batch<'a> {
        vault: &'a mut VaultManager,
        names: Vec<String>,
        pending: Vec<Option<ServerConfigInput>>,
        added: HashMap<usize, String>,
        existing: HashMap<String, String>,
    }

    impl Batch<'_> {
        /// Adds entry `idx` (its jump host first) and returns its vault id. `None` means the
        /// entry is part of a ProxyJump cycle and has not been added yet.
        fn add(&mut self, idx: usize) -> anyhow::Result<Option<String>> {
            let Some(mut item) = self.pending[idx].take() else {
                return Ok(self.added.get(&idx).cloned());
            };
            let jump_alias = item
                .tags
                .iter()
                .position(|t| t.starts_with(PROXY_JUMP_TAG_PREFIX))
                .map(|pos| item.tags.remove(pos)[PROXY_JUMP_TAG_PREFIX.len()..].to_string());
            if let Some(alias) = jump_alias {
                let in_batch = self
                    .names
                    .iter()
                    .position(|n| *n == alias)
                    .filter(|j| *j != idx);
                let mut jump_id = match in_batch {
                    Some(j) => self.add(j)?,
                    None => None,
                };
                if jump_id.is_none() {
                    jump_id = self.existing.get(&alias).cloned();
                }
                match jump_id {
                    Some(id) if item.proxy_jump_id.is_none() => item.proxy_jump_id = Some(id),
                    _ => item.tags.push(format!("{PROXY_JUMP_TAG_PREFIX}{alias}")),
                }
            }
            let id = self.vault.add_server(item)?;
            self.added.insert(idx, id.clone());
            Ok(Some(id))
        }
    }

    let mut existing = HashMap::new();
    for s in vault.list_servers() {
        existing.entry(s.name.clone()).or_insert(s.id);
    }
    let mut batch = Batch {
        names: items.iter().map(display_name).collect(),
        pending: items.into_iter().map(Some).collect(),
        added: HashMap::new(),
        existing,
        vault,
    };
    for idx in 0..batch.pending.len() {
        batch.add(idx)?;
    }
    Ok(batch.added.len())
}

/// Writes one config value so that ssh reads back exactly `value`: control characters (which
/// could start a new directive) are dropped, and anything ssh would split or misread is quoted.
fn quote_ssh_config_value(value: &str) -> String {
    let clean: String = value.chars().filter(|c| !c.is_control()).collect();
    let needs_quotes = clean.is_empty()
        || clean
            .chars()
            .any(|c| c.is_whitespace() || c == '"' || c == '#' || c == '=');
    if !needs_quotes {
        return clean;
    }
    let mut out = String::with_capacity(clean.len() + 2);
    out.push('"');
    let mut chars = clean.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '"' => out.push_str("\\\""),
            // Inside quotes ssh treats a backslash as an escape only before `\`, `"` or `'`;
            // a trailing backslash would otherwise swallow the closing quote.
            '\\' if matches!(chars.peek().copied(), None | Some('\\' | '"' | '\'')) => {
                out.push_str("\\\\");
            }
            other => out.push(other),
        }
    }
    out.push('"');
    out
}

fn ssh_export_alias(s: &ServerSummary) -> String {
    let raw = if s.name.trim().is_empty() {
        &s.host
    } else {
        &s.name
    };
    raw.trim()
        .chars()
        .filter(|c| !c.is_control())
        .map(|c| {
            if c.is_whitespace() || c == '"' || c == '#' {
                '-'
            } else {
                c
            }
        })
        .collect()
}

pub fn export_ssh_config(servers: &[ServerSummary]) -> String {
    let mut out = String::from("# Exported by Glyph v3\n\n");
    for s in servers {
        let alias = ssh_export_alias(s);
        if alias.is_empty() {
            continue;
        }
        out.push_str(&format!("Host {alias}\n"));
        out.push_str(&format!(
            "    HostName {}\n",
            quote_ssh_config_value(&s.host)
        ));
        // Port 0 means "inherit from the host's group"; `Port 0` is not valid
        // for ssh, so the line is left out and ssh uses its own default.
        if s.port != 0 {
            out.push_str(&format!("    Port {}\n", s.port));
        }
        if !s.username.is_empty() {
            out.push_str(&format!(
                "    User {}\n",
                quote_ssh_config_value(&s.username)
            ));
        }
        if !s.private_key_path.is_empty() {
            out.push_str(&format!(
                "    IdentityFile {}\n",
                quote_ssh_config_value(&s.private_key_path)
            ));
        }
        if let Some(jump) = s
            .proxy_jump_id
            .as_deref()
            .and_then(|id| servers.iter().find(|j| j.id == id))
            .map(ssh_export_alias)
            .filter(|a| !a.is_empty())
        {
            out.push_str(&format!("    ProxyJump {jump}\n"));
        }
        if s.forward_agent {
            out.push_str("    ForwardAgent yes\n");
        }
        if s.keepalive_secs > 0 {
            out.push_str(&format!("    ServerAliveInterval {}\n", s.keepalive_secs));
        }
        out.push('\n');
    }
    out
}

// ── PuTTY ───────────────────────────────────────────────────────────────────────────────────

/// `true` when `text` is a Windows registry export rather than a CSV host list.
pub fn looks_like_putty_reg(text: &str) -> bool {
    let head = strip_bom(text).trim_start();
    head.starts_with("Windows Registry Editor")
        || head.starts_with("REGEDIT4")
        || text.contains("\\Sessions\\")
}

/// Parses pasted or loaded text as a PuTTY `.reg` export if it looks like one, else as CSV.
pub fn parse_putty_or_csv(text: &str) -> Vec<ServerConfigInput> {
    if looks_like_putty_reg(text) {
        parse_putty_reg(text)
    } else {
        parse_hosts_csv(text)
    }
}

/// Value of a `.reg` string entry (`"..."`), with `\\` and `\"` unescaped.
fn reg_string_value(raw: &str) -> String {
    let trimmed = raw.trim();
    let inner = trimmed
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .unwrap_or(trimmed);
    let mut out = String::with_capacity(inner.len());
    let mut chars = inner.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next() {
                Some(next) => out.push(next),
                None => out.push('\\'),
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// Parses exported Windows PuTTY registry `.reg` files. Decode the file with
/// [`decode_text_bytes`] first: `regedit` writes UTF-16.
pub fn parse_putty_reg(content: &str) -> Vec<ServerConfigInput> {
    #[derive(Default)]
    struct PuttySess {
        name: String,
        host: String,
        port: u16,
        user: String,
    }

    let mut sessions = Vec::new();
    let mut cur: Option<PuttySess> = None;

    for raw in strip_bom(content).lines() {
        let line = raw.trim();
        if line.starts_with('[') && line.ends_with(']') {
            if let Some(prev) = cur.take() {
                if !prev.host.is_empty() {
                    sessions.push(prev);
                }
            }
            let section = &line[1..line.len() - 1];
            if let Some(pos) = section.rfind("\\Sessions\\") {
                let raw_name = &section[pos + "\\Sessions\\".len()..];
                let decoded = decode_putty_name(raw_name);
                if decoded != "Default Settings" {
                    cur = Some(PuttySess {
                        name: decoded,
                        port: 22,
                        ..Default::default()
                    });
                }
            }
            continue;
        }

        let Some(sess) = cur.as_mut() else {
            continue;
        };
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let key = k.trim().trim_matches('"');
        let val = v.trim();
        match key {
            "HostName" => sess.host = reg_string_value(val),
            "UserName" => sess.user = reg_string_value(val),
            "PortNumber" => {
                if let Some(hex) = val.strip_prefix("dword:") {
                    if let Ok(p) = u32::from_str_radix(hex.trim(), 16) {
                        if (1..=65535).contains(&p) {
                            sess.port = p as u16;
                        }
                    }
                }
            }
            _ => {}
        }
    }
    if let Some(last) = cur {
        if !last.host.is_empty() {
            sessions.push(last);
        }
    }

    sessions
        .into_iter()
        .map(|mut s| {
            // PuTTY accepts `user@host` in the host name field.
            if let Some((user, host)) = s.host.clone().rsplit_once('@') {
                if !user.is_empty() && !host.is_empty() {
                    if s.user.is_empty() {
                        s.user = user.to_string();
                    }
                    s.host = host.to_string();
                }
            }
            ServerConfigInput {
                name: if s.name.is_empty() {
                    s.host.clone()
                } else {
                    s.name
                },
                host: s.host,
                username: if s.user.is_empty() {
                    "root".to_string()
                } else {
                    s.user
                },
                port: s.port,
                tags: vec!["putty".to_string()],
                ..Default::default()
            }
        })
        .collect()
}

// ── CSV ─────────────────────────────────────────────────────────────────────────────────────

/// Splits CSV text into records. Fields may be double-quoted, in which case they can contain
/// commas, line breaks and `""` for a literal quote. Lines starting with `#` are comments.
fn parse_csv_records(content: &str) -> Vec<Vec<String>> {
    let mut records: Vec<Vec<String>> = Vec::new();
    let mut record: Vec<String> = Vec::new();
    let mut field = String::new();
    let mut in_quotes = false;
    let mut quoted_field = false;
    let mut at_record_start = true;

    let mut chars = strip_bom(content).chars().peekable();
    while let Some(c) = chars.next() {
        if in_quotes {
            if c == '"' {
                if chars.peek() == Some(&'"') {
                    field.push('"');
                    chars.next();
                } else {
                    in_quotes = false;
                }
            } else {
                field.push(c);
            }
            continue;
        }
        if at_record_start {
            if c == ' ' || c == '\t' {
                continue;
            }
            if c == '#' {
                // Comment: skip the rest of the line.
                for rest in chars.by_ref() {
                    if rest == '\n' {
                        break;
                    }
                }
                continue;
            }
            at_record_start = false;
        }
        match c {
            '"' if field.trim().is_empty() && !quoted_field => {
                field.clear();
                in_quotes = true;
                quoted_field = true;
            }
            ',' => {
                record.push(if quoted_field {
                    std::mem::take(&mut field)
                } else {
                    std::mem::take(&mut field).trim().to_string()
                });
                quoted_field = false;
            }
            '\r' => {}
            '\n' => {
                record.push(if quoted_field {
                    std::mem::take(&mut field)
                } else {
                    std::mem::take(&mut field).trim().to_string()
                });
                quoted_field = false;
                if record.iter().any(|f| !f.is_empty()) {
                    records.push(std::mem::take(&mut record));
                } else {
                    record.clear();
                }
                at_record_start = true;
            }
            // Text after a closing quote (normally just padding) is not part of the value.
            _ if quoted_field => {}
            other => field.push(other),
        }
    }
    if !at_record_start || !field.is_empty() || !record.is_empty() {
        record.push(if quoted_field {
            field
        } else {
            field.trim().to_string()
        });
        if record.iter().any(|f| !f.is_empty()) {
            records.push(record);
        }
    }
    records
}

/// Parses CSV rows: `name,host,port,username,tags` (tags separated by `;` or `|`).
///
/// A header row is optional and is recognised by its content, wherever the first data line is;
/// when present, its column names (`name`, `host`, `port`, `username`/`user`, `tags`) decide
/// the column order. Quoted fields and a leading byte-order mark are handled. Rows whose host
/// is empty or contains whitespace are skipped.
pub fn parse_hosts_csv(content: &str) -> Vec<ServerConfigInput> {
    let mut records = parse_csv_records(content).into_iter().peekable();

    // Column positions: name, host, port, username, tags.
    let mut cols: [Option<usize>; 5] = [Some(0), Some(1), Some(2), Some(3), Some(4)];
    if let Some(first) = records.peek() {
        let lower: Vec<String> = first
            .iter()
            .map(|c| c.trim().to_ascii_lowercase())
            .collect();
        let find = |names: &[&str]| lower.iter().position(|c| names.contains(&c.as_str()));
        let found = [
            find(&["name", "label", "alias"]),
            find(&["host", "hostname", "address", "ip"]),
            find(&["port"]),
            find(&["username", "user", "login"]),
            find(&["tags", "tag", "labels"]),
        ];
        // A header consists of column names only; a data row that merely contains the word
        // "host" somewhere also has an address in it.
        let recognised = found.iter().flatten().count();
        let non_empty = lower.iter().filter(|c| !c.is_empty()).count();
        let is_header = lower.first().is_some_and(|c| c == "name")
            || (found[1].is_some() && recognised == non_empty);
        if is_header {
            // Columns the header does not name keep their usual position unless the header
            // gave that position to another column.
            for (slot, col) in cols.iter_mut().enumerate() {
                *col = found[slot].or_else(|| (!found.contains(&Some(slot))).then_some(slot));
            }
            records.next();
        }
    }

    let mut out = Vec::new();
    for rec in records {
        let get = |slot: usize| {
            cols[slot]
                .and_then(|i| rec.get(i))
                .map(|s| s.trim())
                .unwrap_or("")
        };
        let host = get(1);
        if host.is_empty() || host.chars().any(|c| c.is_whitespace() || c.is_control()) {
            continue;
        }
        let name = Some(get(0)).filter(|s| !s.is_empty()).unwrap_or(host);
        let port = get(2).parse::<u16>().ok().filter(|&p| p > 0).unwrap_or(22);
        let username = Some(get(3)).filter(|s| !s.is_empty()).unwrap_or("root");
        let tags = get(4)
            .split([';', '|'])
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();

        out.push(ServerConfigInput {
            name: name.to_string(),
            host: host.to_string(),
            port,
            username: username.to_string(),
            tags,
            ..Default::default()
        });
    }
    out
}

fn decode_putty_name(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex_str) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                if let Ok(val) = u8::from_str_radix(hex_str, 16) {
                    out.push(val);
                    i += 3;
                    continue;
                }
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn expand_tilde(path: &str) -> String {
    if let Some(rest) = path.strip_prefix("~/").or_else(|| path.strip_prefix("~\\")) {
        if let Some(base) = BaseDirs::new() {
            return base.home_dir().join(rest).display().to_string();
        }
    }
    path.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn summary(id: &str, name: &str, host: &str) -> ServerSummary {
        ServerSummary {
            id: id.into(),
            name: name.into(),
            host: host.into(),
            username: "root".into(),
            port: 22,
            os: None,
            zerotier: String::new(),
            private_key_path: String::new(),
            auth_method: AuthMethod::Agent,
            ssh_key_id: None,
            proxy_jump_id: None,
            tags: vec![],
            has_password: false,
            group_id: None,
            identity_id: None,
            forward_agent: false,
            keepalive_secs: 0,
            startup_command: String::new(),
            env_vars: vec![],
            port_knock: vec![],
            saved_tunnels: vec![],
            auto_log: false,
        }
    }

    fn parse(raw: &str) -> Vec<ServerConfigInput> {
        parse_ssh_config_inner(raw, None, "localme")
    }

    fn by_name<'a>(list: &'a [ServerConfigInput], name: &str) -> &'a ServerConfigInput {
        list.iter()
            .find(|s| s.name == name)
            .unwrap_or_else(|| panic!("no host named {name}"))
    }

    #[test]
    fn ssh_config_parse_and_export_roundtrip() {
        let raw = r#"
Host *
    User ops
    ServerAliveInterval 30

Host web-prod
    HostName 10.20.30.40
    Port 2222
    IdentityFile ~/.ssh/prod_ed25519
    ForwardAgent yes
"#;
        let parsed = parse_ssh_config(raw);
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].name, "web-prod");
        assert_eq!(parsed[0].host, "10.20.30.40");
        assert_eq!(parsed[0].port, 2222);
        assert_eq!(parsed[0].username, "ops");
        assert!(parsed[0].forward_agent);
        assert_eq!(parsed[0].keepalive_secs, 30);

        let mut sum = summary("1", &parsed[0].name, &parsed[0].host);
        sum.username = parsed[0].username.clone();
        sum.port = parsed[0].port;
        sum.private_key_path = parsed[0].private_key_path.clone();
        sum.forward_agent = parsed[0].forward_agent;
        sum.keepalive_secs = parsed[0].keepalive_secs;
        let exported = export_ssh_config(&[sum]);
        assert!(exported.contains("Host web-prod"));
        assert!(exported.contains("HostName 10.20.30.40"));
        assert!(exported.contains("ForwardAgent yes"));
    }

    #[test]
    fn ssh_match_blocks_do_not_leak_into_the_previous_host() {
        let raw = "\
Host web
    HostName web.internal
    User alice

Match host *.internal exec \"test -f /tmp/x\"
    User mallory
    Port 2200

Match user deploy
    Port 2201

Match originalhost web
    Port 2222

Match host *.internal
    ForwardAgent yes
    Port 9999

Match all
    ServerAliveInterval 45
";
        let hosts = parse(raw);
        assert_eq!(hosts.len(), 1);
        let web = &hosts[0];
        assert_eq!(web.username, "alice");
        // The `exec` and `user` blocks cannot be evaluated and are skipped; `originalhost`
        // can, and its Port comes before the later `Match host` one.
        assert_eq!(web.port, 2222);
        assert!(web.forward_agent);
        assert_eq!(web.keepalive_secs, 45);
    }

    #[test]
    fn ssh_first_value_wins_across_and_within_blocks() {
        let raw = "\
Host db
    User first
    User second
    Port 2201
    IdentityFile /keys/one
    IdentityFile /keys/two

Host db
    Port 2202
    HostName db.example.com

Host *
    User fallback
    HostName ignored.example.com
    Port 2203
";
        let hosts = parse(raw);
        assert_eq!(hosts.len(), 1, "a repeated Host block is still one host");
        assert_eq!(hosts[0].username, "first");
        assert_eq!(hosts[0].port, 2201);
        assert_eq!(hosts[0].host, "db.example.com");
        assert_eq!(hosts[0].private_key_path, "/keys/one");
        assert_eq!(hosts[0].auth_method, AuthMethod::KeyFile);
    }

    #[test]
    fn ssh_wildcard_and_negated_patterns_apply_to_matching_hosts_only() {
        let raw = "\
Host bastion
    HostName bastion.corp

Host prod-*  !prod-legacy
    User deploy
    IdentityFile /keys/prod

Host * !bastion
    ProxyJump jump@bastion:2222
    User everyone

Host prod-web prod-legacy app?.corp other
    Port 2022

Host *.corp
    User corp

Host \"quoted name\"
    HostName q.example.com
";
        let hosts = parse(raw);
        let names: Vec<&str> = hosts.iter().map(|h| h.name.as_str()).collect();
        assert_eq!(
            names,
            ["bastion", "prod-web", "prod-legacy", "other", "quoted name"]
        );

        let bastion = by_name(&hosts, "bastion");
        assert_eq!(bastion.host, "bastion.corp");
        assert_eq!(
            bastion.username, "localme",
            "no User: the local login, not root"
        );
        assert_eq!(bastion.tags, vec!["ssh-config"]);
        let defaulted: Vec<(String, bool)> = parse_ssh_config_entries(raw, None, "localme")
            .into_iter()
            .map(|(h, d)| (h.name, d))
            .collect();
        assert_eq!(
            defaulted,
            [
                ("bastion".to_string(), true),
                ("prod-web".to_string(), false),
                ("prod-legacy".to_string(), false),
                ("other".to_string(), false),
                ("quoted name".to_string(), false),
            ]
        );

        let web = by_name(&hosts, "prod-web");
        assert_eq!(web.username, "deploy");
        assert_eq!(web.private_key_path, "/keys/prod");
        assert_eq!(web.port, 2022);
        assert!(web.tags.contains(&"proxyjump:bastion".to_string()));

        let legacy = by_name(&hosts, "prod-legacy");
        assert_eq!(
            legacy.username, "everyone",
            "negated pattern excludes the prod block"
        );
        assert_eq!(legacy.private_key_path, "");
        assert_eq!(legacy.port, 2022);

        assert_eq!(by_name(&hosts, "quoted name").host, "q.example.com");
    }

    #[test]
    fn ssh_values_keep_hashes_quotes_equals_and_hostname_tokens() {
        let raw = "\
# leading comment
Host=tok
    HostName = %h.example.com   # trailing comment
    User \"svc#1\"
    IdentityFile \"C:\\Users\\First Last\\.ssh\\id_ed25519\"
    ProxyJump none
Host hash
    User a#b
";
        let hosts = parse(raw);
        let tok = by_name(&hosts, "tok");
        assert_eq!(tok.host, "tok.example.com");
        assert_eq!(tok.username, "svc#1");
        assert_eq!(
            tok.private_key_path,
            "C:\\Users\\First Last\\.ssh\\id_ed25519"
        );
        assert_eq!(tok.tags, vec!["ssh-config"]);
        assert_eq!(by_name(&hosts, "hash").username, "a#b");
    }

    #[test]
    fn ssh_include_reads_globbed_files_under_the_including_block() {
        let dir = std::env::temp_dir().join(format!("glyph-sshcfg-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(dir.join("config.d")).unwrap();
        std::fs::write(
            dir.join("config.d").join("10-web.conf"),
            "Host web1\n    HostName 10.0.0.1\n    User fromfile\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("config.d").join("20-db.conf"),
            "Host db1\n    HostName 10.0.0.2\n",
        )
        .unwrap();
        std::fs::write(dir.join("config.d").join("ignored.txt"), "Host nope\n").unwrap();
        std::fs::write(dir.join("gated.conf"), "User gated\nPort 2244\n").unwrap();
        let main = dir.join("config");
        std::fs::write(
            &main,
            "Include config.d/*.conf missing/*.conf\n\nHost db1\n    Include gated.conf\n    User later\n\nHost *\n    User dflt\n",
        )
        .unwrap();

        let hosts = parse_ssh_config_file(&main).unwrap();
        let names: Vec<&str> = hosts.iter().map(|h| h.name.as_str()).collect();
        assert_eq!(names, ["web1", "db1"]);
        let web = by_name(&hosts, "web1");
        assert_eq!(
            (web.host.as_str(), web.username.as_str(), web.port),
            ("10.0.0.1", "fromfile", 22)
        );
        // The include inside `Host db1` applies to db1 only, and comes before `User later`.
        let db = by_name(&hosts, "db1");
        assert_eq!(
            (db.host.as_str(), db.username.as_str(), db.port),
            ("10.0.0.2", "gated", 2244)
        );

        // A file that includes itself must terminate.
        let looped = dir.join("loop.conf");
        std::fs::write(&looped, "Include loop.conf\nHost once\n    HostName h\n").unwrap();
        let hosts = parse_ssh_config_file(&looped).unwrap();
        assert_eq!(hosts.len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn imported_proxy_jumps_become_vault_links() {
        let dir = std::env::temp_dir().join(format!("glyph-import-jump-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut vault = VaultManager::open_for_test(dir.clone(), [9u8; 32]).unwrap();
        let existing_id = vault
            .add_server(ServerConfigInput {
                name: "old-gate".into(),
                host: "gate.example.com".into(),
                username: "u".into(),
                ..Default::default()
            })
            .unwrap();

        // The target is listed before its jump host; one entry points at a server that is
        // already in the vault, one at nothing, and two at each other.
        let raw = "\
Host inner
    HostName 10.1.0.5
    ProxyJump bastion
Host bastion
    HostName bastion.example.com
Host viaold
    ProxyJump old-gate
Host lost
    ProxyJump nowhere
Host loop-a
    ProxyJump loop-b
Host loop-b
    ProxyJump loop-a
";
        let parsed = parse(raw);
        let added = add_imported_servers(&mut vault, parsed).unwrap();
        assert_eq!(added, 6);

        let servers = vault.list_servers();
        let get = |name: &str| servers.iter().find(|s| s.name == name).unwrap();
        assert_eq!(
            get("inner").proxy_jump_id.as_deref(),
            Some(get("bastion").id.as_str())
        );
        assert!(!get("inner")
            .tags
            .iter()
            .any(|t| t.starts_with(PROXY_JUMP_TAG_PREFIX)));
        assert_eq!(get("bastion").proxy_jump_id, None);
        assert_eq!(
            get("viaold").proxy_jump_id.as_deref(),
            Some(existing_id.as_str())
        );
        assert_eq!(get("lost").proxy_jump_id, None);
        assert!(get("lost").tags.contains(&"proxyjump:nowhere".to_string()));
        // A cycle cannot be linked both ways; nothing is lost and nothing loops forever.
        let a = get("loop-a");
        let b = get("loop-b");
        assert!(a.proxy_jump_id.is_some() != b.proxy_jump_id.is_some());

        // Export writes the link back as an alias.
        let exported = export_ssh_config(&servers);
        assert!(exported.contains("Host inner\n    HostName 10.1.0.5\n    Port 22\n"));
        assert!(exported.contains("    ProxyJump bastion\n"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn export_quotes_values_and_strips_control_characters() {
        let mut spaced = summary("1", "My Box", "10.0.0.9");
        spaced.username = "First Last".into();
        spaced.private_key_path = "C:\\Users\\First Last\\.ssh\\id_ed25519".into();
        let mut hostile = summary("2", "evil\nname", "10.0.0.10\n    ProxyCommand rm -rf /");
        hostile.username = "u\r\nProxyCommand x".into();
        hostile.private_key_path = "D:\\keys dir\\".into();

        let exported = export_ssh_config(&[spaced, hostile]);
        assert!(exported.contains("Host My-Box\n"));
        assert!(exported.contains("    User \"First Last\"\n"));
        assert!(exported.contains("    IdentityFile \"C:\\Users\\First Last\\.ssh\\id_ed25519\"\n"));
        // No injected directive lines: every ProxyCommand stays inside a quoted value.
        for line in exported.lines() {
            assert!(!line.trim_start().starts_with("ProxyCommand"), "{exported}");
        }

        // What was exported reads back as the same values.
        let back = parse(&exported);
        let b0 = by_name(&back, "My-Box");
        assert_eq!(b0.host, "10.0.0.9");
        assert_eq!(b0.username, "First Last");
        assert_eq!(
            b0.private_key_path,
            "C:\\Users\\First Last\\.ssh\\id_ed25519"
        );
        let b1 = by_name(&back, "evilname");
        assert_eq!(b1.host, "10.0.0.10    ProxyCommand rm -rf /");
        assert_eq!(b1.username, "uProxyCommand x");
        assert_eq!(b1.private_key_path, "D:\\keys dir\\");
    }

    #[test]
    fn putty_reg_and_csv_parsers_work() {
        let reg = r#"Windows Registry Editor Version 5.00
[HKEY_CURRENT_USER\Software\SimonTatham\PuTTY\Sessions\My%20Prod%20Box]
"HostName"="192.168.50.10"
"UserName"="deploy"
"PortNumber"=dword:000008ae
"#;
        let parsed = parse_putty_reg(reg);
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].name, "My Prod Box");
        assert_eq!(parsed[0].host, "192.168.50.10");
        assert_eq!(parsed[0].username, "deploy");
        assert_eq!(parsed[0].port, 2222);

        let csv = "name,host,port,username,tags\ndb-1,10.0.0.5,5422,postgres,prod;db\n";
        let csv_hosts = parse_hosts_csv(csv);
        assert_eq!(csv_hosts.len(), 1);
        assert_eq!(csv_hosts[0].name, "db-1");
        assert_eq!(csv_hosts[0].port, 5422);
        assert_eq!(csv_hosts[0].tags, vec!["prod", "db"]);
    }

    /// The bytes `regedit` writes: UTF-16LE, byte-order mark, CRLF line ends.
    fn regedit_export_bytes() -> Vec<u8> {
        let text = "Windows Registry Editor Version 5.00\r\n\r\n\
[HKEY_CURRENT_USER\\Software\\SimonTatham\\PuTTY\\Sessions]\r\n\r\n\
[HKEY_CURRENT_USER\\Software\\SimonTatham\\PuTTY\\Sessions\\Default%20Settings]\r\n\
\"HostName\"=\"\"\r\n\
\"PortNumber\"=dword:00000016\r\n\r\n\
[HKEY_CURRENT_USER\\Software\\SimonTatham\\PuTTY\\Sessions\\B%C3%BCro%20NAS]\r\n\
\"Present\"=dword:00000001\r\n\
\"HostName\"=\"admin@nas.b\u{fc}ro.example\"\r\n\
\"Protocol\"=\"ssh\"\r\n\
\"PortNumber\"=dword:00000016\r\n\
\"UserName\"=\"\"\r\n\
\"PublicKeyFile\"=\"C:\\\\Users\\\\me\\\\key.ppk\"\r\n\r\n\
[HKEY_CURRENT_USER\\Software\\SimonTatham\\PuTTY\\Sessions\\edge]\r\n\
\"HostName\"=\"203.0.113.7\"\r\n\
\"UserName\"=\"ops\"\r\n\
\"PortNumber\"=dword:00001f90\r\n\r\n";
        let mut bytes = vec![0xFF, 0xFE];
        for unit in text.encode_utf16() {
            bytes.extend_from_slice(&unit.to_le_bytes());
        }
        bytes
    }

    #[test]
    fn putty_reg_exported_by_regedit_as_utf16_is_read() {
        let bytes = regedit_export_bytes();
        assert!(
            std::str::from_utf8(&bytes).is_err(),
            "fixture must not be UTF-8"
        );
        let text = decode_text_bytes(&bytes);
        assert!(text.starts_with("Windows Registry Editor"));
        assert!(looks_like_putty_reg(&text));

        let hosts = parse_putty_or_csv(&text);
        assert_eq!(hosts.len(), 2);
        assert_eq!(hosts[0].name, "B\u{fc}ro NAS");
        assert_eq!(hosts[0].host, "nas.b\u{fc}ro.example");
        assert_eq!(hosts[0].username, "admin");
        assert_eq!(hosts[0].port, 22);
        assert_eq!(hosts[1].name, "edge");
        assert_eq!(hosts[1].host, "203.0.113.7");
        assert_eq!(hosts[1].username, "ops");
        assert_eq!(hosts[1].port, 8080);

        // Big-endian with a mark, and little-endian without one, decode to the same text.
        let mut be = vec![0xFE, 0xFF];
        for unit in text.encode_utf16() {
            be.extend_from_slice(&unit.to_be_bytes());
        }
        assert_eq!(decode_text_bytes(&be), text);
        assert_eq!(decode_text_bytes(&bytes[2..]), text);
        // UTF-8 with a mark loses the mark; plain UTF-8 and legacy ANSI pass through.
        assert_eq!(decode_text_bytes(b"\xEF\xBB\xBFname,host"), "name,host");
        assert_eq!(decode_text_bytes("b\u{fc}ro".as_bytes()), "b\u{fc}ro");
        assert_eq!(
            decode_text_bytes(b"REGEDIT4\r\nb\xFCro"),
            "REGEDIT4\r\nb\u{fc}ro"
        );
        // A mark that survives as U+FEFF must not hide the header from the parsers.
        assert_eq!(parse_putty_reg(&format!("\u{feff}{text}")).len(), 2);
    }

    #[test]
    fn csv_handles_quotes_bom_comments_and_header_position() {
        let csv = "\u{feff}# exported from a spreadsheet\r\n\r\n\
name,host,port,username,tags\r\n\
\"web, primary\",10.0.0.1,22,root,\"prod;web\"\r\n\
\"say \"\"hi\"\"\" , 10.0.0.2 , 2200 , \"first last\" , a|b\r\n\
\"multi\nline\",10.0.0.3\r\n\
# a comment with a \" quote in it\r\n\
,10.0.0.4,notaport\r\n\
broken row with no host\r\n\
bad,has space.example,22\r\n";
        let hosts = parse_hosts_csv(csv);
        let rows: Vec<(&str, &str, u16, &str)> = hosts
            .iter()
            .map(|h| {
                (
                    h.name.as_str(),
                    h.host.as_str(),
                    h.port,
                    h.username.as_str(),
                )
            })
            .collect();
        assert_eq!(
            rows,
            [
                ("web, primary", "10.0.0.1", 22, "root"),
                ("say \"hi\"", "10.0.0.2", 2200, "first last"),
                ("multi\nline", "10.0.0.3", 22, "root"),
                ("10.0.0.4", "10.0.0.4", 22, "root"),
            ]
        );
        assert_eq!(hosts[0].tags, vec!["prod", "web"]);
        assert_eq!(hosts[1].tags, vec!["a", "b"]);

        // No header: the first row is data, even when a field is the word "host".
        let plain = parse_hosts_csv("host,10.9.9.9\nother,10.9.9.8,2022,me\n");
        assert_eq!(plain.len(), 2);
        assert_eq!(
            (plain[0].name.as_str(), plain[0].host.as_str()),
            ("host", "10.9.9.9")
        );
        assert_eq!(plain[1].username, "me");

        // A header may reorder columns.
        let reordered = parse_hosts_csv("user,host,name\nme,10.8.8.8,box\n");
        assert_eq!(reordered.len(), 1);
        assert_eq!(
            (
                reordered[0].name.as_str(),
                reordered[0].host.as_str(),
                reordered[0].username.as_str()
            ),
            ("box", "10.8.8.8", "me")
        );
        assert_eq!(reordered[0].port, 22);
    }
}
