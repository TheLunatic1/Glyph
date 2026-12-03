use anyhow::{anyhow, bail, Context, Result};
use glyph_core::importers::{default_ssh_config_path, parse_ssh_config};
use glyph_core::models::{
    AuthMethod, HostGroup, ServerConfigInput, ServerSummary, SshKeyAlgorithm,
};
use glyph_core::vault::VaultManager;
use glyph_core::zerotier;
use std::collections::HashSet;
use std::fs;
use std::io::{self, IsTerminal, Write};
use std::path::PathBuf;

/// Opens the local encrypted vault and prompts on the terminal if App Lock is enabled.
pub fn open_unlocked_vault() -> Result<VaultManager> {
    let vault = VaultManager::open_default()?;
    if vault.app_lock_config().enabled {
        if !io::stdin().is_terminal() {
            bail!(
                "Glyph Vault is locked with an App Lock passcode and cannot prompt in non-interactive mode."
            );
        }
        for attempt in 1..=3 {
            let pass = rpassword::prompt_password("Glyph Master Passcode: ")
                .context("Failed reading master passcode")?;
            if vault.verify_app_lock_passcode(&pass) {
                return Ok(vault);
            }
            if attempt < 3 {
                eprintln!("Incorrect passcode ({attempt}/3). Try again.");
            }
        }
        bail!("Too many incorrect Master Passcode attempts.");
    }
    Ok(vault)
}

/// Resolves a Vault server by exact ID, exact case-insensitive name, exact host, or unique prefix.
pub fn resolve_server<'a>(servers: &'a [ServerSummary], query: &str) -> Result<&'a ServerSummary> {
    let q = query.trim();
    if q.is_empty() {
        bail!("Server target cannot be empty");
    }

    if let Some(exact_id) = servers.iter().find(|s| s.id == q) {
        return Ok(exact_id);
    }

    let q_lower = q.to_ascii_lowercase();
    let name_matches: Vec<&ServerSummary> = servers
        .iter()
        .filter(|s| s.name.eq_ignore_ascii_case(q))
        .collect();
    if name_matches.len() == 1 {
        return Ok(name_matches[0]);
    }
    if name_matches.len() > 1 {
        let choices = format_candidates(&name_matches);
        bail!("Ambiguous server name \"{q}\". Matching entries:\n{choices}");
    }

    let host_matches: Vec<&ServerSummary> = servers
        .iter()
        .filter(|s| s.host.eq_ignore_ascii_case(q))
        .collect();
    if host_matches.len() == 1 {
        return Ok(host_matches[0]);
    }
    if host_matches.len() > 1 {
        let choices = format_candidates(&host_matches);
        bail!("Multiple saved servers share host \"{q}\". Specify a server name or ID:\n{choices}");
    }

    let prefix_matches: Vec<&ServerSummary> = servers
        .iter()
        .filter(|s| {
            s.name.to_ascii_lowercase().starts_with(&q_lower)
                || s.id.to_ascii_lowercase().starts_with(&q_lower)
        })
        .collect();
    match prefix_matches.len() {
        1 => Ok(prefix_matches[0]),
        0 => bail!(
            "No saved server matched \"{q}\". Run `glyph ls` to list hosts or use `user@host[:port]`."
        ),
        _ => {
            let choices = format_candidates(&prefix_matches);
            bail!("Ambiguous prefix \"{q}\". Candidates:\n{choices}");
        }
    }
}

fn format_candidates(list: &[&ServerSummary]) -> String {
    list.iter()
        .map(|s| format!("  - {} ({}@{}:{}, id={})", s.name, s.username, s.host, s.port, s.id))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Parses an ad-hoc `user@host` or `user@host:port` (including bracketed IPv6 `[::1]:22`).
pub fn parse_adhoc_target(spec: &str) -> Option<(String, String, u16)> {
    let trimmed = spec.trim();
    let (user_raw, host_port) = trimmed.rsplit_once('@')?;
    let user = user_raw.trim();
    if user.is_empty() || host_port.trim().is_empty() {
        return None;
    }

    let hp = host_port.trim();
    if let Some(rest) = hp.strip_prefix('[') {
        if let Some((ip6, tail)) = rest.split_once(']') {
            if ip6.is_empty() {
                return None;
            }
            if let Some(port_str) = tail.strip_prefix(':') {
                let port: u16 = port_str.parse().ok().filter(|&p| p > 0)?;
                return Some((user.to_string(), ip6.to_string(), port));
            }
            if tail.is_empty() {
                return Some((user.to_string(), ip6.to_string(), 22));
            }
            return None;
        }
    }

    if let Some((h, port_str)) = hp.rsplit_once(':') {
        if !h.is_empty() && !h.contains(':') {
            if let Ok(port) = port_str.parse::<u16>() {
                if port > 0 {
                    return Some((user.to_string(), h.to_string(), port));
                }
            }
        }
    }

    Some((user.to_string(), hp.to_string(), 22))
}

fn truncate_col(text: &str, max_chars: usize) -> String {
    let count = text.chars().count();
    if count <= max_chars || max_chars < 4 {
        return text.to_string();
    }
    let prefix: String = text.chars().take(max_chars - 1).collect();
    format!("{prefix}…")
}

fn confirm_yes(prompt: &str) -> Result<bool> {
    eprint!("{prompt} [y/N]: ");
    io::stderr().flush()?;
    let mut line = String::new();
    io::stdin().read_line(&mut line)?;
    let ans = line.trim().to_ascii_lowercase();
    Ok(ans == "y" || ans == "yes")
}

pub fn cmd_ls(json_out: bool) -> Result<()> {
    let vault = open_unlocked_vault()?;
    let servers = vault.list_servers();

    if json_out {
        println!("{}", serde_json::to_string_pretty(&servers)?);
        return Ok(());
    }

    if servers.is_empty() {
        println!("No servers saved in Glyph Vault.");
        println!("Add one with `glyph add --name prod --host 1.2.3.4 --user root` or import with `glyph import ssh-config`.");
        return Ok(());
    }

    println!(
        "{:<22} {:<28} {:<16} {:<18} {:<10} TAGS",
        "NAME", "TARGET", "AUTH", "ZEROTIER", "OS"
    );
    println!("{}", "-".repeat(106));
    for s in &servers {
        let name = if s.name.is_empty() { &s.host } else { &s.name };
        let target = format!("{}@{}:{}", s.username, s.host, s.port);
        let auth = match s.auth_method {
            AuthMethod::Password => "password",
            AuthMethod::VaultKey => "vault-key",
            AuthMethod::KeyFile => "key-file",
            AuthMethod::Agent => "agent",
        };
        let zt = if s.zerotier.trim().is_empty() {
            "—"
        } else {
            s.zerotier.trim()
        };
        let os = s.os.as_deref().unwrap_or("—");
        let tags = if s.tags.is_empty() {
            "—".to_string()
        } else {
            s.tags.join(",")
        };
        println!(
            "{:<22} {:<28} {:<16} {:<18} {:<10} {}",
            truncate_col(name, 21),
            truncate_col(&target, 27),
            auth,
            truncate_col(zt, 17),
            truncate_col(os, 9),
            tags
        );
    }
    println!("\nTotal: {} server(s)", servers.len());
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub fn cmd_add(
    name: String,
    host: String,
    user: String,
    port: u16,
    key: Option<String>,
    vault_key: Option<String>,
    zerotier_id: Option<String>,
    proxy_jump: Option<String>,
    group: Option<String>,
    tags: Vec<String>,
    password_prompt: bool,
    forward_agent: bool,
) -> Result<()> {
    let mut vault = open_unlocked_vault()?;

    if let Some(ref zt) = zerotier_id {
        let trimmed = zt.trim();
        if !trimmed.is_empty() {
            zerotier::parse_network_id(trimmed)?;
        }
    }

    let password = if password_prompt {
        let pw = rpassword::prompt_password(format!("SSH password for {user}@{host}: "))?;
        if pw.is_empty() {
            None
        } else {
            Some(pw)
        }
    } else {
        None
    };

    let ssh_key_id = if let Some(ref vk) = vault_key {
        let found = vault
            .list_ssh_keys()
            .into_iter()
            .find(|k| k.id == *vk || k.name.eq_ignore_ascii_case(vk))
            .ok_or_else(|| anyhow!("Vault SSH key \"{vk}\" not found"))?;
        Some(found.id)
    } else {
        None
    };

    let proxy_jump_id = if let Some(ref pj) = proxy_jump {
        let servers = vault.list_servers();
        let found = resolve_server(&servers, pj)?;
        Some(found.id.clone())
    } else {
        None
    };

    let group_id = if let Some(ref gq) = group {
        let found = vault
            .list_groups()
            .iter()
            .find(|g| g.id == *gq || g.name.eq_ignore_ascii_case(gq))
            .ok_or_else(|| anyhow!("Host group \"{gq}\" not found"))?;
        Some(found.id.clone())
    } else {
        None
    };

    let auth_method = if ssh_key_id.is_some() {
        AuthMethod::VaultKey
    } else if key.as_ref().is_some_and(|k| !k.trim().is_empty()) {
        AuthMethod::KeyFile
    } else {
        AuthMethod::Password
    };

    let clean_name = if name.trim().is_empty() {
        host.trim().to_string()
    } else {
        name.trim().to_string()
    };

    let input = ServerConfigInput {
        name: clean_name.clone(),
        host: host.trim().to_string(),
        username: user.trim().to_string(),
        port,
        password,
        zerotier: zerotier_id.unwrap_or_default().trim().to_string(),
        private_key_path: key.unwrap_or_default().trim().to_string(),
        auth_method,
        ssh_key_id,
        proxy_jump_id,
        tags,
        group_id,
        forward_agent,
        ..Default::default()
    };

    let id = vault.add_server(input)?;
    println!("Saved server \"{clean_name}\" ({user}@{}:{port}) [id={id}]", host.trim());
    Ok(())
}

pub fn cmd_rm(target: &str, yes: bool) -> Result<()> {
    let mut vault = open_unlocked_vault()?;
    let servers = vault.list_servers();
    let srv = resolve_server(&servers, target)?.clone();
    let label = format!("{} ({}@{}:{})", srv.name, srv.username, srv.host, srv.port);
    if !yes && !confirm_yes(&format!("Delete saved server {label}?"))? {
        println!("Cancelled.");
        return Ok(());
    }
    vault.delete_server(&srv.id)?;
    println!("Removed server {label}.");
    Ok(())
}

pub fn cmd_groups() -> Result<()> {
    let vault = open_unlocked_vault()?;
    let groups: &[HostGroup] = vault.list_groups();
    if groups.is_empty() {
        println!("No host groups configured.");
        return Ok(());
    }
    println!("{:<24} {:<16} {:<10} TAGS", "NAME", "ID", "PORT");
    println!("{}", "-".repeat(72));
    for g in groups {
        let port = g
            .default_port
            .map(|p| p.to_string())
            .unwrap_or_else(|| "—".to_string());
        let tags = if g.tags.is_empty() {
            "—".to_string()
        } else {
            g.tags.join(",")
        };
        println!(
            "{:<24} {:<16} {:<10} {}",
            truncate_col(&g.name, 23),
            truncate_col(&g.id, 15),
            port,
            tags
        );
    }
    Ok(())
}

pub fn cmd_keys_list() -> Result<()> {
    let vault = open_unlocked_vault()?;
    let keys = vault.list_ssh_keys();
    if keys.is_empty() {
        println!("No SSH keys stored in Vault. Generate one with `glyph keys generate <name>`.");
        return Ok(());
    }
    println!("{:<22} {:<12} {:<48} PASSPHRASE", "NAME", "ALGO", "SHA256");
    println!("{}", "-".repeat(94));
    for k in &keys {
        println!(
            "{:<22} {:<12} {:<48} {}",
            truncate_col(&k.name, 21),
            k.algorithm,
            truncate_col(&k.fingerprint_sha256, 47),
            if k.has_passphrase { "yes" } else { "no" }
        );
    }
    Ok(())
}

pub fn cmd_keys_generate(name: &str, algo_str: &str, passphrase_prompt: bool) -> Result<()> {
    let algo = match algo_str.trim().to_ascii_lowercase().as_str() {
        "ed25519" => SshKeyAlgorithm::Ed25519,
        "rsa" | "rsa4096" | "rsa-4096" => SshKeyAlgorithm::Rsa4096,
        "ecdsa" | "ecdsa-p256" | "p256" => SshKeyAlgorithm::EcdsaP256,
        other => bail!("Unsupported algorithm \"{other}\". Choose: ed25519, rsa4096, ecdsa-p256"),
    };
    let passphrase = if passphrase_prompt {
        let p1 = rpassword::prompt_password("Optional key passphrase (empty for none): ")?;
        if p1.is_empty() {
            None
        } else {
            let p2 = rpassword::prompt_password("Confirm passphrase: ")?;
            if p1 != p2 {
                bail!("Passphrases did not match");
            }
            Some(p1)
        }
    } else {
        None
    };

    let mut vault = open_unlocked_vault()?;
    let created = vault.generate_ssh_key(name, algo, passphrase.as_deref())?;
    println!("Generated {} key \"{}\" [{}]", created.algorithm, created.name, created.fingerprint_sha256);
    println!("\nPublic key:\n{}", created.public_key_openssh);
    Ok(())
}

pub fn cmd_keys_pub(target: &str) -> Result<()> {
    let vault = open_unlocked_vault()?;
    let keys = vault.list_ssh_keys();
    let found = keys
        .iter()
        .find(|k| k.id == target || k.name.eq_ignore_ascii_case(target))
        .ok_or_else(|| anyhow!("Vault SSH key \"{target}\" not found"))?;
    println!("{}", found.public_key_openssh);
    Ok(())
}

pub fn cmd_known_hosts_list() -> Result<()> {
    let vault = open_unlocked_vault()?;
    let entries = vault.list_known_hosts();
    if entries.is_empty() {
        println!("No trusted host fingerprints stored in Glyph Vault.");
        return Ok(());
    }
    println!("{:<28} {:<16} {:<48} TRUSTED", "HOST:PORT", "ALGO", "SHA256");
    println!("{}", "-".repeat(110));
    for kh in entries {
        println!(
            "{:<28} {:<16} {:<48} {}",
            truncate_col(&kh.host_port, 27),
            truncate_col(&kh.algorithm, 15),
            truncate_col(&kh.fingerprint_sha256, 47),
            kh.added_at
        );
    }
    Ok(())
}

pub fn cmd_known_hosts_rm(host_port: &str) -> Result<()> {
    let mut vault = open_unlocked_vault()?;
    vault.remove_known_host(host_port)?;
    println!("Removed known host entry for {host_port}.");
    Ok(())
}

pub fn cmd_import_ssh_config(path: Option<PathBuf>) -> Result<()> {
    let target_path = match path {
        Some(p) => p,
        None => default_ssh_config_path()
            .ok_or_else(|| anyhow!("Unable to locate default ~/.ssh/config path"))?,
    };
    let content = fs::read_to_string(&target_path)
        .with_context(|| format!("Failed to read SSH config at {}", target_path.display()))?;
    let parsed = parse_ssh_config(&content);
    if parsed.is_empty() {
        println!("No concrete Host entries found in {}.", target_path.display());
        return Ok(());
    }

    let mut vault = open_unlocked_vault()?;
    let existing: HashSet<(String, u16, String)> = vault
        .list_servers()
        .into_iter()
        .map(|s| (s.host.to_ascii_lowercase(), s.port, s.username))
        .collect();

    let mut added = 0usize;
    let mut skipped = 0usize;
    for entry in parsed {
        let key = (
            entry.host.to_ascii_lowercase(),
            entry.port,
            entry.username.clone(),
        );
        if existing.contains(&key) {
            skipped += 1;
            continue;
        }
        vault.add_server(entry)?;
        added += 1;
    }

    println!(
        "Imported {added} server(s) from {} ({skipped} duplicate(s) skipped).",
        target_path.display()
    );
    Ok(())
}

pub fn cmd_export_vault(out_path: PathBuf) -> Result<()> {
    let vault = open_unlocked_vault()?;
    let pass1 = rpassword::prompt_password("Backup encryption password: ")?;
    if pass1.is_empty() {
        bail!("Backup encryption password cannot be empty");
    }
    let pass2 = rpassword::prompt_password("Confirm backup password: ")?;
    if pass1 != pass2 {
        bail!("Passwords do not match");
    }

    let encrypted = vault.export_servers_encrypted(&pass1, None)?;
    fs::write(&out_path, encrypted)
        .with_context(|| format!("Failed writing backup to {}", out_path.display()))?;
    println!("Exported encrypted .glyph backup to {}", out_path.display());
    Ok(())
}

pub fn cmd_import_vault(in_path: PathBuf) -> Result<()> {
    let mut vault = open_unlocked_vault()?;
    let raw = fs::read_to_string(&in_path)
        .with_context(|| format!("Failed reading backup file {}", in_path.display()))?;
    let pass = rpassword::prompt_password("Backup decryption password: ")?;
    let decoded = vault.decode_import_servers(&raw, &pass)?;
    let count = vault.import_servers(decoded)?;
    println!("Imported {count} server(s) from {}.", in_path.display());
    Ok(())
}

pub fn cmd_zerotier_info() -> Result<()> {
    let node_id = zerotier::local_node_id_if_known();
    println!("Glyph Built-in ZeroTier Engine (`libzt`)");
    match node_id {
        Some(id) => {
            println!("  Node ID:  {id}");
            println!("  Note:     Authorize `{id}` on private networks at https://my.zerotier.com.");
        }
        None => {
            println!("  Node ID:  Not generated yet (auto-created on first ZeroTier connection).");
        }
    }
    if let Some(proj) = directories::ProjectDirs::from("com", "glyph", "Glyph") {
        println!(
            "  Storage:  {}",
            proj.data_local_dir().join("zt_node").display()
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_server(id: &str, name: &str, host: &str, user: &str) -> ServerSummary {
        ServerSummary {
            id: id.into(),
            name: name.into(),
            host: host.into(),
            username: user.into(),
            port: 22,
            os: Some("ubuntu".into()),
            zerotier: String::new(),
            private_key_path: String::new(),
            auth_method: AuthMethod::Password,
            ssh_key_id: None,
            proxy_jump_id: None,
            tags: Vec::new(),
            has_password: false,
            group_id: None,
            identity_id: None,
            forward_agent: false,
            keepalive_secs: 30,
            startup_command: String::new(),
            env_vars: Vec::new(),
            port_knock: Vec::new(),
            saved_tunnels: Vec::new(),
            auto_log: false,
        }
    }

    #[test]
    fn parses_adhoc_targets_ipv4_hostname_and_ipv6() {
        assert_eq!(
            parse_adhoc_target("root@10.0.0.5"),
            Some(("root".into(), "10.0.0.5".into(), 22))
        );
        assert_eq!(
            parse_adhoc_target("ubuntu@prod.example.com:2222"),
            Some(("ubuntu".into(), "prod.example.com".into(), 2222))
        );
        assert_eq!(
            parse_adhoc_target("admin@[fc00::1]:2022"),
            Some(("admin".into(), "fc00::1".into(), 2022))
        );
        assert_eq!(parse_adhoc_target("prod-server"), None);
        assert_eq!(parse_adhoc_target("@10.0.0.1"), None);
    }

    #[test]
    fn resolves_server_by_id_name_host_or_unique_prefix_and_rejects_ambiguous() {
        let servers = vec![
            sample_server("srv-111", "Home Lab", "10.55.200.95", "root"),
            sample_server("srv-222", "Prod Alpha", "203.0.113.10", "ubuntu"),
            sample_server("srv-223", "Prod Beta", "203.0.113.11", "ubuntu"),
        ];

        assert_eq!(resolve_server(&servers, "srv-222").unwrap().name, "Prod Alpha");
        assert_eq!(resolve_server(&servers, "home lab").unwrap().id, "srv-111");
        assert_eq!(
            resolve_server(&servers, "203.0.113.11").unwrap().id,
            "srv-223"
        );
        assert_eq!(resolve_server(&servers, "Home").unwrap().id, "srv-111");
        assert!(resolve_server(&servers, "Prod").is_err());
        assert!(resolve_server(&servers, "missing").is_err());
    }
}
