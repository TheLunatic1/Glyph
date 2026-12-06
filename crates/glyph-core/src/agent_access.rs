//! What AI agents may do through the loopback API and the MCP server.
//!
//! The settings live in a small JSON file next to the API token
//! (`~/.glyph/agent_access.json`), not in the vault, so the desktop app, the API and
//! any other Glyph front end can read them without unlocking anything. Every field is
//! optional when reading: a missing field takes the safe value.

use crate::crypto::write_restricted_file;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

pub const AGENT_ACCESS_FILE_NAME: &str = "agent_access.json";

/// How much of the agent API is switched on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AgentAccessMode {
    /// Every API request is refused.
    Off,
    /// Agents may list, read and fetch statistics. Running commands, writing or
    /// deleting files, changing containers, starting or stopping tunnels and adding
    /// secrets or snippets are refused.
    #[default]
    ReadOnly,
    /// Every tool is available, including command execution.
    Full,
}

impl AgentAccessMode {
    pub const ALL: &'static [AgentAccessMode] = &[
        AgentAccessMode::Off,
        AgentAccessMode::ReadOnly,
        AgentAccessMode::Full,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            AgentAccessMode::Off => "off",
            AgentAccessMode::ReadOnly => "read-only",
            AgentAccessMode::Full => "full",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            AgentAccessMode::Off => "Off",
            AgentAccessMode::ReadOnly => "Read-only",
            AgentAccessMode::Full => "Full access",
        }
    }
}

impl std::fmt::Display for AgentAccessMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.label())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct AgentAccessSettings {
    pub mode: AgentAccessMode,
    /// Let an agent-initiated connection accept and save the host key of a server
    /// Glyph has never connected to. Off by default: the agent is told to have the
    /// user connect once in the app. A changed key is refused either way.
    pub auto_trust_new_host_keys: bool,
    /// Let an agent start a reverse (-R) tunnel that listens on a non-loopback
    /// address of the server, or that forwards to a host other than this machine's
    /// loopback interface. Off by default.
    pub allow_non_loopback_remote_tunnels: bool,
}

impl AgentAccessSettings {
    /// What a Glyph install that predates this file gets: the behaviour it already had
    /// for the access level, with the two newer protections switched on.
    pub fn for_existing_install() -> Self {
        Self {
            mode: AgentAccessMode::Full,
            ..Self::default()
        }
    }
}

/// The settings file that belongs to an API token file: same directory.
pub fn agent_access_settings_path(token_path: &Path) -> PathBuf {
    token_path.with_file_name(AGENT_ACCESS_FILE_NAME)
}

/// `Ok(None)` when the file does not exist. An unreadable or malformed file is an
/// error, so the caller can refuse access instead of guessing.
pub fn load_agent_access_settings(path: &Path) -> Result<Option<AgentAccessSettings>> {
    let raw = match std::fs::read_to_string(path) {
        Ok(raw) => raw,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => {
            return Err(e).with_context(|| format!("Failed to read {}", path.display()));
        }
    };
    let raw = raw.trim_start_matches('\u{feff}');
    let parsed = serde_json::from_str(raw)
        .with_context(|| format!("{} is not valid agent access settings", path.display()))?;
    Ok(Some(parsed))
}

pub fn save_agent_access_settings(path: &Path, settings: &AgentAccessSettings) -> Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("Failed to create {}", parent.display()))?;
        }
    }
    let mut text = serde_json::to_string_pretty(settings)?;
    text.push('\n');
    write_restricted_file(path, text.as_bytes())
}

/// Marker written next to the settings file once it has existed, so the one-time
/// upgrade grant ([`AgentAccessSettings::for_existing_install`]) is never given again,
/// for example after the settings file is deleted.
pub const AGENT_ACCESS_MIGRATED_MARKER: &str = ".agent_access_migrated";

fn migration_marker_path(settings_path: &Path) -> PathBuf {
    settings_path.with_file_name(AGENT_ACCESS_MIGRATED_MARKER)
}

fn write_migration_marker(marker: &Path) {
    if marker.exists() {
        return;
    }
    if let Err(e) = write_restricted_file(marker, b"1\n") {
        log::warn!(
            "Could not record that agent access settings were set up ({}): {e:#}",
            marker.display()
        );
    }
}

/// Loads the settings, creating the file on first use.
///
/// `existing_install` says whether this machine was already set up for agents before
/// these settings existed (the desktop app checks for the API token file and a
/// configured MCP client). Such an install keeps full access, because its owner
/// relies on it; every other install starts read-only. That grant is given only once:
/// after the settings file has existed, a missing file is recreated read-only.
pub fn load_or_init_agent_access_settings(
    path: &Path,
    existing_install: bool,
) -> Result<AgentAccessSettings> {
    let marker = migration_marker_path(path);
    // Any settings file, even a broken one, means the upgrade has already happened.
    if path.exists() {
        write_migration_marker(&marker);
    }
    if let Some(found) = load_agent_access_settings(path)? {
        return Ok(found);
    }
    let initial = if existing_install && !marker.exists() {
        AgentAccessSettings::for_existing_install()
    } else {
        AgentAccessSettings::default()
    };
    save_agent_access_settings(path, &initial)?;
    write_migration_marker(&marker);
    Ok(initial)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_file(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "glyph-agent-access-{tag}-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir.join(AGENT_ACCESS_FILE_NAME)
    }

    #[test]
    fn default_is_read_only_with_protections_on() {
        let d = AgentAccessSettings::default();
        assert_eq!(d.mode, AgentAccessMode::ReadOnly);
        assert!(!d.auto_trust_new_host_keys);
        assert!(!d.allow_non_loopback_remote_tunnels);
    }

    #[test]
    fn missing_fields_take_safe_values() {
        let s: AgentAccessSettings = serde_json::from_str("{}").unwrap();
        assert_eq!(s, AgentAccessSettings::default());
        let s: AgentAccessSettings = serde_json::from_str(r#"{"mode":"full"}"#).unwrap();
        assert_eq!(s.mode, AgentAccessMode::Full);
        assert!(!s.auto_trust_new_host_keys);
        assert!(!s.allow_non_loopback_remote_tunnels);
    }

    #[test]
    fn mode_names_round_trip() {
        for mode in AgentAccessMode::ALL {
            let json = serde_json::to_string(mode).unwrap();
            assert_eq!(json, format!("\"{}\"", mode.as_str()));
            assert_eq!(
                serde_json::from_str::<AgentAccessMode>(&json).unwrap(),
                *mode
            );
        }
    }

    #[test]
    fn new_install_starts_read_only_and_existing_install_keeps_full() {
        let fresh = temp_file("fresh");
        let s = load_or_init_agent_access_settings(&fresh, false).unwrap();
        assert_eq!(s.mode, AgentAccessMode::ReadOnly);
        assert!(fresh.exists());

        let upgraded = temp_file("upgraded");
        let s = load_or_init_agent_access_settings(&upgraded, true).unwrap();
        assert_eq!(s.mode, AgentAccessMode::Full);
        assert!(!s.auto_trust_new_host_keys);

        // Once written, the file decides, whatever the caller thinks about the install.
        let again = load_or_init_agent_access_settings(&upgraded, false).unwrap();
        assert_eq!(again.mode, AgentAccessMode::Full);

        let _ = std::fs::remove_dir_all(fresh.parent().unwrap());
        let _ = std::fs::remove_dir_all(upgraded.parent().unwrap());
    }

    #[test]
    fn upgrade_grant_is_one_time_and_deleting_the_file_does_not_restore_it() {
        let path = temp_file("one-time");
        let s = load_or_init_agent_access_settings(&path, true).unwrap();
        assert_eq!(s.mode, AgentAccessMode::Full);
        assert!(migration_marker_path(&path).exists());

        // The owner lowers access, then deletes the file: a restart must not give
        // full access back.
        save_agent_access_settings(
            &path,
            &AgentAccessSettings {
                mode: AgentAccessMode::Off,
                ..AgentAccessSettings::default()
            },
        )
        .unwrap();
        std::fs::remove_file(&path).unwrap();
        let s = load_or_init_agent_access_settings(&path, true).unwrap();
        assert_eq!(s.mode, AgentAccessMode::ReadOnly);

        // A file that already existed (written before the marker) also records it.
        let older = temp_file("pre-marker");
        save_agent_access_settings(&older, &AgentAccessSettings::default()).unwrap();
        load_or_init_agent_access_settings(&older, true).unwrap();
        std::fs::remove_file(&older).unwrap();
        let s = load_or_init_agent_access_settings(&older, true).unwrap();
        assert_eq!(s.mode, AgentAccessMode::ReadOnly);

        // A broken file that is then deleted counts as set up too.
        let broken = temp_file("broken-then-deleted");
        std::fs::write(&broken, "not json").unwrap();
        assert!(load_or_init_agent_access_settings(&broken, true).is_err());
        std::fs::remove_file(&broken).unwrap();
        let s = load_or_init_agent_access_settings(&broken, true).unwrap();
        assert_eq!(s.mode, AgentAccessMode::ReadOnly);

        let _ = std::fs::remove_dir_all(path.parent().unwrap());
        let _ = std::fs::remove_dir_all(older.parent().unwrap());
        let _ = std::fs::remove_dir_all(broken.parent().unwrap());
    }

    #[test]
    fn malformed_file_is_an_error_and_is_left_alone() {
        let path = temp_file("bad");
        std::fs::write(&path, r#"{"mode":"everything"}"#).unwrap();
        assert!(load_agent_access_settings(&path).is_err());
        assert!(load_or_init_agent_access_settings(&path, true).is_err());
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            r#"{"mode":"everything"}"#
        );
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn save_then_load_round_trips() {
        let path = temp_file("roundtrip");
        let s = AgentAccessSettings {
            mode: AgentAccessMode::Off,
            auto_trust_new_host_keys: true,
            allow_non_loopback_remote_tunnels: true,
        };
        save_agent_access_settings(&path, &s).unwrap();
        assert_eq!(load_agent_access_settings(&path).unwrap(), Some(s));
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }
}
