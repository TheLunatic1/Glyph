use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum TunnelDirection {
    #[default]
    Local,
    Remote,
    Dynamic,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum KnockProtocol {
    #[default]
    Tcp,
    Udp,
}

impl std::fmt::Display for KnockProtocol {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Tcp => write!(f, "tcp"),
            Self::Udp => write!(f, "udp"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PortKnockStep {
    #[serde(default)]
    pub protocol: KnockProtocol,
    pub port: u16,
    #[serde(default = "default_knock_delay_ms")]
    pub delay_ms: u64,
}

fn default_knock_delay_ms() -> u64 {
    120
}

pub fn format_port_knock(steps: &[PortKnockStep]) -> String {
    steps
        .iter()
        .map(|s| format!("{}:{}", s.protocol, s.port))
        .collect::<Vec<_>>()
        .join(", ")
}

pub fn parse_port_knock(raw: &str) -> Vec<PortKnockStep> {
    raw.split([',', ';', ' '])
        .filter_map(|tok| {
            let t = tok.trim();
            if t.is_empty() {
                return None;
            }
            if let Some((proto, port_str)) = t.split_once(':') {
                let port: u16 = port_str.trim().parse().ok()?;
                if port == 0 {
                    return None;
                }
                let protocol = if proto.trim().eq_ignore_ascii_case("udp") {
                    KnockProtocol::Udp
                } else {
                    KnockProtocol::Tcp
                };
                Some(PortKnockStep {
                    protocol,
                    port,
                    delay_ms: default_knock_delay_ms(),
                })
            } else {
                let port: u16 = t.parse().ok()?;
                (port > 0).then_some(PortKnockStep {
                    protocol: KnockProtocol::Tcp,
                    port,
                    delay_ms: default_knock_delay_ms(),
                })
            }
        })
        .collect()
}

pub fn format_env_vars(vars: &[(String, String)]) -> String {
    vars.iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join(", ")
}

pub fn parse_env_vars(raw: &str) -> Vec<(String, String)> {
    raw.split([',', ';', '\n'])
        .filter_map(|part| {
            let trimmed = part.trim();
            let (k, v) = trimmed.split_once('=')?;
            let k = k.trim();
            if k.is_empty() {
                return None;
            }
            Some((k.to_string(), v.trim().to_string()))
        })
        .collect()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SavedTunnelRule {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub direction: TunnelDirection,
    #[serde(default)]
    pub local_port: u16,
    #[serde(default)]
    pub remote_host: String,
    #[serde(default)]
    pub remote_port: u16,
    #[serde(default = "default_tcp")]
    pub protocol: String,
    #[serde(default)]
    pub auto_start: bool,
    /// Remote (-R) rules only: the address the server is asked to listen on. Empty
    /// means loopback, as in OpenSSH. Not written when empty, so rules saved by
    /// older versions keep their exact shape.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub bind_address: String,
}

fn default_tcp() -> String {
    "tcp".to_string()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum AuthMethod {
    #[default]
    Password,
    VaultKey,
    KeyFile,
    Agent,
}

impl std::fmt::Display for AuthMethod {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Password => write!(f, "Password (or Auto-Detect)"),
            Self::VaultKey => write!(f, "Vault SSH Key"),
            Self::KeyFile => write!(f, "Private Key File"),
            Self::Agent => write!(f, "SSH Agent"),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HostGroup {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub parent_id: Option<String>,
    #[serde(default)]
    pub identity_id: Option<String>,
    #[serde(default)]
    pub proxy_jump_id: Option<String>,
    #[serde(default)]
    pub default_port: Option<u16>,
    #[serde(default)]
    pub tags: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IdentityEntry {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub username: String,
    #[serde(default)]
    pub auth_method: AuthMethod,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub password: Option<String>,
    #[serde(default)]
    pub ssh_key_id: Option<String>,
    #[serde(default)]
    pub private_key_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub passphrase: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IdentitySummary {
    pub id: String,
    pub name: String,
    pub username: String,
    pub auth_method: AuthMethod,
    pub ssh_key_id: Option<String>,
    pub private_key_path: String,
    pub has_password: bool,
    pub has_passphrase: bool,
}

impl From<&IdentityEntry> for IdentitySummary {
    fn from(e: &IdentityEntry) -> Self {
        Self {
            id: e.id.clone(),
            name: e.name.clone(),
            username: e.username.clone(),
            auth_method: e.auth_method,
            ssh_key_id: e.ssh_key_id.clone(),
            private_key_path: e.private_key_path.clone(),
            has_password: e.password.as_ref().is_some_and(|p| !p.is_empty()),
            has_passphrase: e.passphrase.as_ref().is_some_and(|p| !p.is_empty()),
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct IdentityInput {
    pub name: String,
    pub username: String,
    pub auth_method: AuthMethod,
    pub password: Option<String>,
    pub ssh_key_id: Option<String>,
    pub private_key_path: String,
    pub passphrase: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SnippetPackage {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub snippets: Vec<CommandSnippet>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HighlightRule {
    pub id: String,
    pub name: String,
    pub pattern: String,
    pub color_hex: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
}

fn default_true() -> bool {
    true
}

/// App lock: a passcode screen in front of the app. It gates the user interface
/// only. It does not encrypt anything and is not part of the vault key, which is
/// held by the OS keychain.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AppLockConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub password_hash: Option<String>,
    #[serde(default)]
    pub idle_timeout_mins: u32,
    /// Consecutive wrong passcodes since the last successful unlock.
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub failed_attempts: u32,
    /// Unix time in milliseconds before which further attempts are refused.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_not_before_ms: Option<i64>,
}

fn is_zero_u32(v: &u32) -> bool {
    *v == 0
}

/// Result of one app-lock passcode attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppLockAttempt {
    Unlocked,
    /// Wrong passcode. `retry_after_secs` is non-zero once attempts are being delayed.
    Wrong {
        retry_after_secs: u64,
    },
    /// Too many wrong passcodes; this attempt was not checked.
    Throttled {
        retry_after_secs: u64,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum SyncBackend {
    #[default]
    None,
    LocalFolder,
    WebDav,
}

impl std::fmt::Display for SyncBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::None => write!(f, "Disabled"),
            Self::LocalFolder => write!(f, "Local Sync Folder (E2EE)"),
            Self::WebDav => write!(f, "WebDAV Server (E2EE)"),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncConfig {
    #[serde(default)]
    pub backend: SyncBackend,
    #[serde(default)]
    pub folder_path: String,
    #[serde(default)]
    pub webdav_url: String,
    #[serde(default)]
    pub webdav_username: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub encrypted_webdav_password: Option<String>,
    #[serde(default)]
    pub last_sync_at: Option<String>,
    /// Permit a plain `http://` WebDAV endpoint, which sends the WebDAV password
    /// unencrypted. Off unless the user opts in (for example for a NAS on a trusted LAN).
    #[serde(default)]
    pub allow_insecure_http: bool,
}

#[derive(Debug, Clone, Default)]
pub struct SyncMergeStats {
    pub servers_added: usize,
    pub groups_added: usize,
    pub identities_added: usize,
    pub packages_added: usize,
    pub keys_added: usize,
    pub secrets_added: usize,
    /// Local records replaced by a newer remote version (all record types).
    pub records_updated: usize,
    /// Local records removed because they were deleted on another device.
    pub records_deleted: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ServerEntry {
    pub id: String,
    pub name: String,
    pub host: String,
    pub username: String,
    #[serde(default = "default_port")]
    pub port: u16,
    #[serde(default)]
    pub os: Option<String>,
    #[serde(default)]
    pub zerotier: String,
    #[serde(default, alias = "private_key_path", alias = "privateKey")]
    pub private_key_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub password: Option<String>,

    // v3 extended fields (default cleanly when importing v2/mobile .glyph backups)
    #[serde(default)]
    pub auth_method: AuthMethod,
    #[serde(default)]
    pub ssh_key_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub passphrase: Option<String>,
    #[serde(default)]
    pub proxy_jump_id: Option<String>,
    #[serde(default)]
    pub tags: Vec<String>,

    // v3 groups, identities, connection options, saved tunnels and auto-logging
    // (all default when absent)
    #[serde(default)]
    pub group_id: Option<String>,
    #[serde(default)]
    pub identity_id: Option<String>,
    #[serde(default)]
    pub forward_agent: bool,
    #[serde(default = "default_keepalive")]
    pub keepalive_secs: u16,
    #[serde(default)]
    pub startup_command: String,
    #[serde(default)]
    pub env_vars: Vec<(String, String)>,
    #[serde(default)]
    pub port_knock: Vec<PortKnockStep>,
    #[serde(default)]
    pub saved_tunnels: Vec<SavedTunnelRule>,
    #[serde(default)]
    pub auto_log: bool,
}

fn default_port() -> u16 {
    22
}

fn default_keepalive() -> u16 {
    15
}

/// Safe public view of a server without decrypted secret fields.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ServerSummary {
    pub id: String,
    pub name: String,
    pub host: String,
    pub username: String,
    pub port: u16,
    pub os: Option<String>,
    pub zerotier: String,
    pub private_key_path: String,
    pub auth_method: AuthMethod,
    pub ssh_key_id: Option<String>,
    pub proxy_jump_id: Option<String>,
    pub tags: Vec<String>,
    pub has_password: bool,
    #[serde(default)]
    pub group_id: Option<String>,
    #[serde(default)]
    pub identity_id: Option<String>,
    #[serde(default)]
    pub forward_agent: bool,
    #[serde(default = "default_keepalive")]
    pub keepalive_secs: u16,
    #[serde(default)]
    pub startup_command: String,
    #[serde(default)]
    pub env_vars: Vec<(String, String)>,
    #[serde(default)]
    pub port_knock: Vec<PortKnockStep>,
    #[serde(default)]
    pub saved_tunnels: Vec<SavedTunnelRule>,
    #[serde(default)]
    pub auto_log: bool,
}

impl From<&ServerEntry> for ServerSummary {
    fn from(s: &ServerEntry) -> Self {
        Self {
            id: s.id.clone(),
            name: s.name.clone(),
            host: s.host.clone(),
            username: s.username.clone(),
            port: s.port,
            os: s.os.clone(),
            zerotier: s.zerotier.clone(),
            private_key_path: s.private_key_path.clone(),
            auth_method: s.auth_method,
            ssh_key_id: s.ssh_key_id.clone(),
            proxy_jump_id: s.proxy_jump_id.clone(),
            tags: s.tags.clone(),
            has_password: s.password.as_ref().is_some_and(|p| !p.is_empty()),
            group_id: s.group_id.clone(),
            identity_id: s.identity_id.clone(),
            forward_agent: s.forward_agent,
            keepalive_secs: s.keepalive_secs,
            startup_command: s.startup_command.clone(),
            env_vars: s.env_vars.clone(),
            port_knock: s.port_knock.clone(),
            saved_tunnels: s.saved_tunnels.clone(),
            auto_log: s.auto_log,
        }
    }
}

/// The sign-in method a saved server really uses, for display. A `Password` server tries its
/// password first and an attached key after it, so one that has a key and no password is a
/// key server. Follows the same inheritance as `VaultManager::get_connection_config`.
/// `key_exists` says whether a Vault SSH key id is in this vault.
pub fn effective_auth_method(
    server: &ServerSummary,
    groups: &[HostGroup],
    identities: &[IdentitySummary],
    key_exists: impl Fn(&str) -> bool,
) -> AuthMethod {
    let attached = |method: AuthMethod, id: &Option<String>, path: &str| match id {
        Some(id) if method == AuthMethod::VaultKey || key_exists(id) => Some(AuthMethod::VaultKey),
        _ if !path.trim().is_empty() => Some(AuthMethod::KeyFile),
        _ => None,
    };
    let mut method = server.auth_method;
    let mut has_password = server.has_password;
    let mut key = attached(method, &server.ssh_key_id, &server.private_key_path);

    let mut identity_ids: Vec<&str> = server.identity_id.as_deref().into_iter().collect();
    let mut seen = std::collections::HashSet::new();
    let mut next = server.group_id.as_deref();
    while let Some(group) = next
        .filter(|id| seen.insert(*id))
        .and_then(|id| groups.iter().find(|g| g.id == id))
    {
        identity_ids.extend(group.identity_id.as_deref());
        next = group.parent_id.as_deref();
    }
    for identity in identity_ids
        .iter()
        .filter_map(|id| identities.iter().find(|i| i.id == *id))
    {
        has_password |= identity.has_password;
        if key.is_none() {
            key = attached(
                identity.auth_method,
                &identity.ssh_key_id,
                &identity.private_key_path,
            );
            if method == AuthMethod::Password {
                method = identity.auth_method;
            }
        }
    }

    match method {
        AuthMethod::Agent => AuthMethod::Agent,
        AuthMethod::Password if has_password => AuthMethod::Password,
        AuthMethod::Password => key.unwrap_or(AuthMethod::Password),
        // Set to use a key, but none is attached: the password is what is left.
        _ if key.is_none() && has_password => AuthMethod::Password,
        _ => method,
    }
}

/// What one server puts into a `.glyph` export, so the person can be told before exporting.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExportItem {
    pub server_id: String,
    pub name: String,
    pub has_password: bool,
    /// An SSH key or key file is attached. Private keys are never part of the export.
    pub key_left_out: bool,
    /// Id and name of the jump host the server connects through.
    pub jump_host: Option<(String, String)>,
}

/// What the person should know before exporting `items`, one sentence group per entry.
pub fn describe_export(items: &[&ExportItem]) -> Vec<String> {
    let mut out = Vec::new();
    let with_password = items.iter().filter(|i| i.has_password).count();
    if with_password > 0 {
        out.push(format!(
            "The file will contain the saved passwords of {with_password} server(s). Anyone who \
             has the file and its password can read them."
        ));
    }
    let keys: Vec<&str> = items
        .iter()
        .filter(|i| i.key_left_out)
        .map(|i| i.name.as_str())
        .collect();
    if !keys.is_empty() {
        out.push(format!(
            "SSH private keys are not included. The key must be added by hand on the other \
             computer for: {}.",
            keys.join(", ")
        ));
    }
    for item in items {
        if let Some((id, jump)) = &item.jump_host {
            if !items.iter().any(|i| &i.server_id == id) {
                out.push(format!(
                    "{} connects through the jump host {jump}, which is not in this export.",
                    item.name
                ));
            }
        }
    }
    out
}

/// Result of importing servers from a `.glyph` file.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ImportReport {
    pub added: usize,
    /// Servers that need attention, each with what is missing.
    pub missing: Vec<ImportedServerNotes>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportedServerNotes {
    pub server_id: String,
    pub name: String,
    pub notes: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct ServerConfigInput {
    pub id: Option<String>,
    pub name: String,
    pub host: String,
    pub username: String,
    pub port: u16,
    pub password: Option<String>,
    pub zerotier: String,
    pub private_key_path: String,
    pub auth_method: AuthMethod,
    pub ssh_key_id: Option<String>,
    pub passphrase: Option<String>,
    pub proxy_jump_id: Option<String>,
    pub tags: Vec<String>,
    pub group_id: Option<String>,
    pub identity_id: Option<String>,
    pub forward_agent: bool,
    pub keepalive_secs: u16,
    pub startup_command: String,
    pub env_vars: Vec<(String, String)>,
    pub port_knock: Vec<PortKnockStep>,
    pub saved_tunnels: Vec<SavedTunnelRule>,
    pub auto_log: bool,
}

impl Default for ServerConfigInput {
    fn default() -> Self {
        Self {
            id: None,
            name: String::new(),
            host: String::new(),
            username: String::new(),
            port: 22,
            password: None,
            zerotier: String::new(),
            private_key_path: String::new(),
            auth_method: AuthMethod::Password,
            ssh_key_id: None,
            passphrase: None,
            proxy_jump_id: None,
            tags: Vec::new(),
            group_id: None,
            identity_id: None,
            forward_agent: false,
            keepalive_secs: default_keepalive(),
            startup_command: String::new(),
            env_vars: Vec::new(),
            port_knock: Vec::new(),
            saved_tunnels: Vec::new(),
            auto_log: false,
        }
    }
}

/// Fully resolved connection settings, including decrypted credentials.
/// `Debug` is implemented by hand so the secrets cannot reach a log through `{:?}`.
#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConnectionConfig {
    pub host: String,
    pub port: u16,
    pub username: String,
    pub password: Option<String>,
    pub private_key_path: Option<String>,
    pub private_key_pem: Option<String>,
    pub passphrase: Option<String>,
    pub auth_method: AuthMethod,
    pub zerotier: String,
    pub proxy_jump: Option<Box<ConnectionConfig>>,
    #[serde(default)]
    pub forward_agent: bool,
    #[serde(default = "default_keepalive")]
    pub keepalive_secs: u16,
    #[serde(default)]
    pub env_vars: Vec<(String, String)>,
    #[serde(default)]
    pub port_knock: Vec<PortKnockStep>,
    /// Why an attached key that is not required was left out. Shown only if login fails.
    #[serde(default)]
    pub skipped_key: Option<String>,
}

impl std::fmt::Debug for ConnectionConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        fn redacted(v: &Option<String>) -> &'static str {
            if v.is_some() {
                "<redacted>"
            } else {
                "None"
            }
        }
        let env_names: Vec<&str> = self.env_vars.iter().map(|(k, _)| k.as_str()).collect();
        f.debug_struct("ConnectionConfig")
            .field("host", &self.host)
            .field("port", &self.port)
            .field("username", &self.username)
            .field("password", &redacted(&self.password))
            .field("private_key_path", &self.private_key_path)
            .field("private_key_pem", &redacted(&self.private_key_pem))
            .field("passphrase", &redacted(&self.passphrase))
            .field("auth_method", &self.auth_method)
            .field("zerotier", &self.zerotier)
            .field("proxy_jump", &self.proxy_jump)
            .field("forward_agent", &self.forward_agent)
            .field("keepalive_secs", &self.keepalive_secs)
            .field("env_vars", &env_names)
            .field("port_knock_steps", &self.port_knock.len())
            .field("skipped_key", &self.skipped_key)
            .finish()
    }
}

impl Default for ConnectionConfig {
    fn default() -> Self {
        Self {
            host: String::new(),
            port: 22,
            username: "root".to_string(),
            password: None,
            private_key_path: None,
            private_key_pem: None,
            passphrase: None,
            auth_method: AuthMethod::Password,
            zerotier: String::new(),
            proxy_jump: None,
            forward_agent: false,
            keepalive_secs: default_keepalive(),
            env_vars: Vec::new(),
            port_knock: Vec::new(),
            skipped_key: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum SshKeyAlgorithm {
    #[default]
    Ed25519,
    Rsa4096,
    EcdsaP256,
}

impl std::fmt::Display for SshKeyAlgorithm {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Ed25519 => write!(f, "Ed25519"),
            Self::Rsa4096 => write!(f, "RSA-4096"),
            Self::EcdsaP256 => write!(f, "ECDSA-P256"),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SshKeyEntry {
    pub id: String,
    pub name: String,
    pub algorithm: String,
    pub fingerprint_sha256: String,
    pub public_key_openssh: String,
    /// Encrypted private key payload stored in vault.
    pub encrypted_private_key: String,
    pub has_passphrase: bool,
    pub created_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SshKeySummary {
    pub id: String,
    pub name: String,
    pub algorithm: String,
    pub fingerprint_sha256: String,
    pub public_key_openssh: String,
    pub has_passphrase: bool,
    pub created_at: String,
}

impl From<&SshKeyEntry> for SshKeySummary {
    fn from(k: &SshKeyEntry) -> Self {
        Self {
            id: k.id.clone(),
            name: k.name.clone(),
            algorithm: k.algorithm.clone(),
            fingerprint_sha256: k.fingerprint_sha256.clone(),
            public_key_openssh: k.public_key_openssh.clone(),
            has_passphrase: k.has_passphrase,
            created_at: k.created_at.clone(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KnownHostEntry {
    pub host_port: String,
    pub algorithm: String,
    pub fingerprint_sha256: String,
    pub added_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostKeyStatus {
    Trusted,
    Unknown,
    Mismatch { expected: String, actual: String },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SecretEntry {
    pub id: String,
    pub name: String,
    /// Encrypted in local vault; plain when exported inside an encrypted `.glyph` file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
}

#[derive(Debug, Clone)]
pub struct SecretSummary {
    pub id: String,
    pub name: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CommandSnippet {
    pub id: u64,
    pub name: String,
    pub cmd: String,
    #[serde(default)]
    pub uses: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CpuCoreStat {
    pub id: String,
    pub pct: f32,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TempReading {
    pub label: String,
    pub celsius: f32,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MemStats {
    pub total_mb: f32,
    pub used_mb: f32,
    pub free_mb: f32,
    pub buff_cache_mb: f32,
    pub swap_total_mb: f32,
    pub swap_used_mb: f32,
    pub swap_free_mb: f32,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiskMount {
    pub source: String,
    pub size: String,
    pub used: String,
    pub avail: String,
    pub pct: f32,
    pub mountpoint: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NetInterfaceStat {
    pub iface: String,
    pub rx_bytes: u64,
    pub tx_bytes: u64,
    pub rx_bps: f64,
    pub tx_bps: f64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GpuInfo {
    pub index: String,
    pub name: String,
    pub util_pct: f32,
    pub temp_c: f32,
    pub mem_total_mb: f32,
    pub mem_used_mb: f32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TelemetrySnapshot {
    pub cpu_pct: f32,
    pub mem_pct: f32,
    pub disk_pct: f32,
    /// None = not reported yet, Some(-1.0) = NO_GPU, Some(val) = average GPU utilization %
    pub gpu_pct: Option<f32>,
    pub uptime: String,
    pub active_users: String,
    pub load_avg: Option<[String; 3]>,
    pub tasks_line: String,
    pub cores: Vec<CpuCoreStat>,
    pub temps: Vec<TempReading>,
    pub mem: MemStats,
    pub disks: Vec<DiskMount>,
    pub net_interfaces: Vec<NetInterfaceStat>,
    pub total_rx_bps: f64,
    pub total_tx_bps: f64,
    pub gpus: Vec<GpuInfo>,
    pub no_gpu_detected: bool,
}

impl Default for TelemetrySnapshot {
    fn default() -> Self {
        Self {
            cpu_pct: 0.0,
            mem_pct: 0.0,
            disk_pct: 0.0,
            gpu_pct: None,
            uptime: "Loading...".to_string(),
            active_users: "0".to_string(),
            load_avg: None,
            tasks_line: String::new(),
            cores: Vec::new(),
            temps: Vec::new(),
            mem: MemStats::default(),
            disks: Vec::new(),
            net_interfaces: Vec::new(),
            total_rx_bps: 0.0,
            total_tx_bps: 0.0,
            gpus: Vec::new(),
            no_gpu_detected: false,
        }
    }
}
