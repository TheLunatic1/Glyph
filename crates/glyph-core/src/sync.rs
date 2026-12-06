use crate::crypto::write_shared_file;
use crate::models::{SyncBackend, SyncConfig, SyncMergeStats};
use crate::updater::ensure_rustls_ring_provider;
use crate::vault::VaultManager;
use anyhow::{anyhow, Context, Result};
use chrono::Utc;
use std::fs;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

const SYNC_FILENAME: &str = "glyph_sync_v3.glyph";

/// Minimum length of the passphrase when a sync location is first set up. An
/// existing snapshot keeps working with whatever passphrase it already has.
pub const SYNC_MIN_PASSPHRASE_CHARS: usize = 8;

/// Set to `1` to allow a plain `http://` WebDAV endpoint without changing the
/// saved sync settings.
pub const SYNC_ALLOW_INSECURE_HTTP_ENV: &str = "GLYPH_SYNC_ALLOW_INSECURE_HTTP";

/// How often a WebDAV sync starts over when another device uploads in between.
const WEBDAV_CONFLICT_RETRIES: usize = 3;

#[derive(Debug, Clone)]
pub struct SyncOutcome {
    pub stats: SyncMergeStats,
    pub synced_at: String,
    pub destination: String,
}

/// The snapshot holds every saved password and private key and sits on shared
/// storage, so a new one is not created under a trivially short passphrase.
fn check_new_snapshot_passphrase(passphrase: &str) -> Result<()> {
    if passphrase.chars().count() < SYNC_MIN_PASSPHRASE_CHARS {
        return Err(anyhow!(
            "Choose a sync passphrase of at least {SYNC_MIN_PASSPHRASE_CHARS} characters. \
             It is the only protection for the passwords and private keys in the sync file."
        ));
    }
    Ok(())
}

fn sync_local_folder(
    vault: &mut VaultManager,
    cfg: &SyncConfig,
    passphrase: &str,
) -> Result<SyncOutcome> {
    let folder = cfg.folder_path.trim();
    if folder.is_empty() {
        return Err(anyhow!("Local sync folder path is required"));
    }
    let dir = Path::new(folder);
    fs::create_dir_all(dir)
        .with_context(|| format!("Failed to create sync folder {}", dir.display()))?;
    let target = dir.join(SYNC_FILENAME);

    let existing = if target.exists() {
        fs::read_to_string(&target)
            .with_context(|| format!("Failed to read {}", target.display()))?
    } else {
        String::new()
    };
    let stats = if existing.trim().is_empty() {
        check_new_snapshot_passphrase(passphrase)?;
        vault.refresh()?;
        SyncMergeStats::default()
    } else {
        vault.merge_sync_snapshot(&existing, passphrase)?
    };

    let updated_blob = vault.export_full_sync_snapshot(passphrase)?;
    write_shared_file(&target, updated_blob.as_bytes())
        .with_context(|| format!("Failed to write {}", target.display()))?;

    let now = Utc::now().to_rfc3339();
    vault.mark_synced_at(now.clone())?;
    Ok(SyncOutcome {
        stats,
        synced_at: now,
        destination: target.display().to_string(),
    })
}

fn is_loopback_host(host: &str) -> bool {
    let host = host.trim_start_matches('[').trim_end_matches(']');
    host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

/// Returns the snapshot URL and whether plain HTTP is permitted for it. WebDAV
/// uses Basic authentication, so over `http://` the account password crosses the
/// network in the clear; that needs an explicit opt-in, except towards this machine.
fn resolve_webdav_url(cfg: &SyncConfig) -> Result<(String, bool)> {
    let raw_url = cfg.webdav_url.trim().trim_end_matches('/');
    if raw_url.is_empty() {
        return Err(anyhow!("WebDAV endpoint URL is required"));
    }
    let parsed = reqwest::Url::parse(raw_url)
        .map_err(|e| anyhow!("WebDAV endpoint URL is not valid: {e}"))?;
    let insecure_allowed = match parsed.scheme() {
        "https" => false,
        "http" => {
            let opted_in = cfg.allow_insecure_http
                || std::env::var(SYNC_ALLOW_INSECURE_HTTP_ENV).as_deref() == Ok("1");
            if !opted_in && !parsed.host_str().is_some_and(is_loopback_host) {
                return Err(anyhow!(
                    "The WebDAV URL uses http://, which would send your WebDAV user name and \
                     password over the network unencrypted. Use an https:// URL. If this is a \
                     server on a network you trust, allow insecure HTTP in the sync settings \
                     (or set {SYNC_ALLOW_INSECURE_HTTP_ENV}=1)."
                ));
            }
            true
        }
        other => {
            return Err(anyhow!(
                "WebDAV endpoint URL must start with https:// (got {other}://)"
            ));
        }
    };
    let file_url = if raw_url.ends_with(".glyph") {
        raw_url.to_string()
    } else {
        format!("{raw_url}/{SYNC_FILENAME}")
    };
    Ok((file_url, insecure_allowed))
}

fn webdav_client_and_url(cfg: &SyncConfig) -> Result<(reqwest::Client, String)> {
    ensure_rustls_ring_provider();
    let (file_url, insecure_allowed) = resolve_webdav_url(cfg)?;
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(20))
        .user_agent("Glyph-Desktop-v3")
        // Also refuses a redirect from https:// to http://.
        .https_only(!insecure_allowed)
        .build()?;
    Ok((client, file_url))
}

struct RemoteSnapshot {
    body: String,
    /// Strong ETag of the fetched snapshot, when the server sent one.
    etag: Option<String>,
}

async fn webdav_get_remote(
    client: &reqwest::Client,
    file_url: &str,
    user: &str,
    pass: &str,
) -> Result<Option<RemoteSnapshot>> {
    let mut get_req = client.get(file_url);
    if !user.is_empty() {
        get_req = get_req.basic_auth(user, Some(pass));
    }
    let get_resp = get_req.send().await.context("WebDAV GET failed")?;
    if get_resp.status().is_success() {
        let etag = get_resp
            .headers()
            .get(reqwest::header::ETAG)
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            // If-Match needs a strong validator; weak ones (W/"...") never match.
            .filter(|v| !v.is_empty() && !v.starts_with("W/"))
            .map(str::to_string);
        Ok(Some(RemoteSnapshot {
            body: get_resp.text().await?,
            etag,
        }))
    } else if get_resp.status().as_u16() == 404 {
        Ok(None)
    } else {
        Err(anyhow!(
            "WebDAV GET returned unexpected status {}",
            get_resp.status()
        ))
    }
}

enum PutOutcome {
    Stored,
    /// The remote snapshot changed after it was fetched (HTTP 412).
    Conflict,
}

async fn webdav_put_remote(
    client: &reqwest::Client,
    file_url: &str,
    user: &str,
    pass: &str,
    body: String,
    if_match: Option<&str>,
) -> Result<PutOutcome> {
    let mut put_req = client
        .put(file_url)
        .header("Content-Type", "text/plain; charset=utf-8")
        .body(body);
    // Only overwrite the snapshot that was merged: if another device uploaded in
    // the meantime the server answers 412 and the sync starts over.
    if let Some(etag) = if_match {
        put_req = put_req.header(reqwest::header::IF_MATCH, etag);
    }
    if !user.is_empty() {
        put_req = put_req.basic_auth(user, Some(pass));
    }
    let put_resp = put_req.send().await.context("WebDAV PUT failed")?;
    if put_resp.status().as_u16() == 412 && if_match.is_some() {
        return Ok(PutOutcome::Conflict);
    }
    if !put_resp.status().is_success() {
        return Err(anyhow!("WebDAV PUT returned status {}", put_resp.status()));
    }
    Ok(PutOutcome::Stored)
}

fn conflict_error() -> anyhow::Error {
    anyhow!(
        "Another device kept updating the sync file while this sync was running. \
         Nothing was lost; run the sync again."
    )
}

/// Merges the fetched snapshot (if any) into the vault and returns the snapshot to upload.
fn merge_and_export(
    vault: &mut VaultManager,
    remote: Option<&RemoteSnapshot>,
    passphrase: &str,
) -> Result<(SyncMergeStats, String)> {
    let stats = match remote.map(|r| r.body.trim()) {
        Some(text) if !text.is_empty() => vault.merge_sync_snapshot(text, passphrase)?,
        _ => {
            check_new_snapshot_passphrase(passphrase)?;
            vault.refresh()?;
            SyncMergeStats::default()
        }
    };
    Ok((stats, vault.export_full_sync_snapshot(passphrase)?))
}

pub async fn run_e2ee_sync(
    vault: &mut VaultManager,
    passphrase: &str,
    webdav_password_plain: Option<&str>,
) -> Result<SyncOutcome> {
    if passphrase.is_empty() {
        return Err(anyhow!("E2EE Sync passphrase is required"));
    }
    let cfg = vault.sync_config().clone();
    match cfg.backend {
        SyncBackend::None => Err(anyhow!("Sync backend is currently disabled")),
        SyncBackend::LocalFolder => sync_local_folder(vault, &cfg, passphrase),
        SyncBackend::WebDav => {
            let (client, file_url) = webdav_client_and_url(&cfg)?;
            let user = cfg.webdav_username.trim().to_string();
            let pass = match webdav_password_plain.filter(|s| !s.is_empty()) {
                Some(p) => p.to_string(),
                None => vault.decrypt_webdav_password()?.unwrap_or_default(),
            };
            for _ in 0..WEBDAV_CONFLICT_RETRIES {
                let remote = webdav_get_remote(&client, &file_url, &user, &pass).await?;
                let (stats, updated_blob) = merge_and_export(vault, remote.as_ref(), passphrase)?;
                let etag = remote.as_ref().and_then(|r| r.etag.as_deref());
                match webdav_put_remote(&client, &file_url, &user, &pass, updated_blob, etag)
                    .await?
                {
                    PutOutcome::Conflict => continue,
                    PutOutcome::Stored => {
                        let now = Utc::now().to_rfc3339();
                        vault.mark_synced_at(now.clone())?;
                        return Ok(SyncOutcome {
                            stats,
                            synced_at: now,
                            destination: file_url,
                        });
                    }
                }
            }
            Err(conflict_error())
        }
    }
}

/// Runs E2EE sync using short mutex critical sections so the vault lock is never
/// held across async WebDAV network operations.
pub async fn run_e2ee_sync_locked(
    vault: &Arc<Mutex<VaultManager>>,
    passphrase: &str,
    webdav_password_plain: Option<&str>,
) -> Result<SyncOutcome> {
    if passphrase.is_empty() {
        return Err(anyhow!("E2EE Sync passphrase is required"));
    }

    let (cfg, webdav_pass) = {
        let guard = vault.lock().map_err(|_| anyhow!("Vault mutex poisoned"))?;
        let cfg = guard.sync_config().clone();
        let pass = match webdav_password_plain.filter(|s| !s.is_empty()) {
            Some(p) => p.to_string(),
            None => guard.decrypt_webdav_password()?.unwrap_or_default(),
        };
        (cfg, pass)
    };

    match cfg.backend {
        SyncBackend::None => Err(anyhow!("Sync backend is currently disabled")),
        SyncBackend::LocalFolder => {
            let mut guard = vault.lock().map_err(|_| anyhow!("Vault mutex poisoned"))?;
            sync_local_folder(&mut guard, &cfg, passphrase)
        }
        SyncBackend::WebDav => {
            let (client, file_url) = webdav_client_and_url(&cfg)?;
            let user = cfg.webdav_username.trim().to_string();
            for _ in 0..WEBDAV_CONFLICT_RETRIES {
                let remote = webdav_get_remote(&client, &file_url, &user, &webdav_pass).await?;
                let (stats, updated_blob) = {
                    let mut guard = vault.lock().map_err(|_| anyhow!("Vault mutex poisoned"))?;
                    merge_and_export(&mut guard, remote.as_ref(), passphrase)?
                };
                let etag = remote.as_ref().and_then(|r| r.etag.as_deref());
                match webdav_put_remote(&client, &file_url, &user, &webdav_pass, updated_blob, etag)
                    .await?
                {
                    PutOutcome::Conflict => continue,
                    PutOutcome::Stored => {
                        let now = Utc::now().to_rfc3339();
                        let mut guard =
                            vault.lock().map_err(|_| anyhow!("Vault mutex poisoned"))?;
                        guard.mark_synced_at(now.clone())?;
                        return Ok(SyncOutcome {
                            stats,
                            synced_at: now,
                            destination: file_url,
                        });
                    }
                }
            }
            Err(conflict_error())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn webdav_cfg(url: &str, allow_insecure_http: bool) -> SyncConfig {
        SyncConfig {
            backend: SyncBackend::WebDav,
            webdav_url: url.to_string(),
            allow_insecure_http,
            ..Default::default()
        }
    }

    #[test]
    fn webdav_url_requires_https_unless_opted_in() {
        let (url, insecure) =
            resolve_webdav_url(&webdav_cfg("https://dav.example.com/glyph/", false)).unwrap();
        assert_eq!(
            url,
            format!("https://dav.example.com/glyph/{SYNC_FILENAME}")
        );
        assert!(!insecure);

        let (url, _) =
            resolve_webdav_url(&webdav_cfg("https://dav.example.com/x/custom.glyph", false))
                .unwrap();
        assert_eq!(url, "https://dav.example.com/x/custom.glyph");

        let err = resolve_webdav_url(&webdav_cfg("http://nas.local/dav", false))
            .unwrap_err()
            .to_string();
        assert!(err.contains("unencrypted"), "{err}");

        // Explicit opt-in and same-machine endpoints are allowed.
        let (_, insecure) = resolve_webdav_url(&webdav_cfg("http://nas.local/dav", true)).unwrap();
        assert!(insecure);
        assert!(resolve_webdav_url(&webdav_cfg("http://127.0.0.1:8080/dav", false)).is_ok());
        assert!(resolve_webdav_url(&webdav_cfg("http://localhost/dav", false)).is_ok());
        assert!(resolve_webdav_url(&webdav_cfg("http://[::1]:8080/dav", false)).is_ok());

        assert!(resolve_webdav_url(&webdav_cfg("ftp://nas.local/dav", false)).is_err());
        assert!(resolve_webdav_url(&webdav_cfg("nas.local/dav", false)).is_err());
        assert!(resolve_webdav_url(&webdav_cfg("   ", false)).is_err());
    }

    #[test]
    fn new_snapshot_needs_a_real_passphrase() {
        assert!(check_new_snapshot_passphrase("short").is_err());
        assert!(check_new_snapshot_passphrase("long enough passphrase").is_ok());
    }
}
