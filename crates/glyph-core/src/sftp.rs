use crate::ssh::{posix_quote, ExecOptions, SshSession};
use anyhow::{anyhow, Context, Result};
use russh_sftp::client::error::Error as SftpError;
use russh_sftp::client::fs::File as SftpFile;
use russh_sftp::client::SftpSession;
use russh_sftp::protocol::{FileAttributes, OpenFlags, StatusCode};
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

const MAX_EDIT_FILE_BYTES: usize = 5 * 1024 * 1024;
const TRANSFER_CHUNK_BYTES: usize = 32 * 1024;
/// Recursive `cp` / `rm` on the server can legitimately run for a long time.
const REMOTE_FILE_COMMAND_TIMEOUT: Duration = Duration::from_secs(3600);
/// Marker in the names of the temporary files used while replacing a remote file.
pub const PARTIAL_FILE_MARKER: &str = ".glyph-part-";
const BACKUP_FILE_MARKER: &str = ".glyph-old-";

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SftpEntry {
    pub filename: String,
    pub path: String,
    pub is_dir: bool,
    pub is_symlink: bool,
    pub size: u64,
    pub permissions: u32,
    pub modified: Option<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransferKind {
    Upload,
    Download,
    RemoteCopy,
}

#[derive(Debug, Clone)]
pub struct SftpProgress {
    pub transfer_id: String,
    pub kind: TransferKind,
    pub filename: String,
    pub transferred: u64,
    pub total: u64,
}

pub fn join_remote_path(dir: &str, name: &str) -> String {
    let trimmed_name = name.trim_start_matches('/');
    if dir.is_empty() || dir == "/" {
        format!("/{trimmed_name}")
    } else {
        format!("{}/{trimmed_name}", dir.trim_end_matches('/'))
    }
}

pub fn format_permissions_octal(perms: u32) -> String {
    format!("{:03o}", perms & 0o777)
}

impl SshSession {
    pub async fn sftp_session(&self) -> Result<Arc<SftpSession>> {
        let mut slot = self.inner.sftp.lock().await;
        if let Some(existing) = slot.as_ref() {
            return Ok(Arc::clone(existing));
        }

        let channel = self
            .open_session_channel("SSH session channel for SFTP")
            .await?;
        channel
            .request_subsystem(true, "sftp")
            .await
            .context("Failed to start SFTP subsystem")?;

        let session = SftpSession::new(channel.into_stream())
            .await
            .context("SFTP handshake failed")?;
        session.set_timeout(30);
        let arc = Arc::new(session);
        *slot = Some(Arc::clone(&arc));
        Ok(arc)
    }

    pub async fn reset_sftp_session(&self) {
        if let Some(old) = self.inner.sftp.lock().await.take() {
            let _ = old.close().await;
        }
    }

    pub async fn sftp_readdir(&self, path: &str) -> Result<Vec<SftpEntry>> {
        let sftp = self.sftp_session().await?;
        let dir = match sftp.read_dir(path).await {
            Ok(d) => d,
            Err(_) => {
                // Retry once with a fresh SFTP channel in case the server closed idle subsystem
                self.reset_sftp_session().await;
                let fresh = self.sftp_session().await?;
                fresh
                    .read_dir(path)
                    .await
                    .with_context(|| format!("Failed to list directory {path}"))?
            }
        };

        let mut entries: Vec<SftpEntry> = dir
            .into_iter()
            .map(|entry| {
                let meta = entry.metadata();
                let filename = entry.file_name();
                SftpEntry {
                    path: join_remote_path(path, &filename),
                    filename,
                    is_dir: meta.is_dir(),
                    is_symlink: meta.is_symlink(),
                    size: meta.size.unwrap_or(0),
                    permissions: meta.permissions.unwrap_or(0) & 0o7777,
                    modified: meta.mtime,
                }
            })
            .collect();

        entries.sort_by(|a, b| {
            b.is_dir.cmp(&a.is_dir).then_with(|| {
                a.filename
                    .to_ascii_lowercase()
                    .cmp(&b.filename.to_ascii_lowercase())
            })
        });
        Ok(entries)
    }

    pub async fn sftp_read_text(&self, path: &str) -> Result<String> {
        let sftp = self.sftp_session().await?;
        if let Ok(meta) = sftp.metadata(path).await {
            if meta.size.unwrap_or(0) as usize > MAX_EDIT_FILE_BYTES {
                return Err(anyhow!(
                    "File exceeds {} MB inline editor limit; use Download instead.",
                    MAX_EDIT_FILE_BYTES / (1024 * 1024)
                ));
            }
        }
        let mut file = sftp
            .open(path)
            .await
            .with_context(|| format!("Failed to open remote file {path}"))?;
        let mut buf = Vec::new();
        let mut chunk = [0u8; TRANSFER_CHUNK_BYTES];
        loop {
            let n = file.read(&mut chunk).await?;
            if n == 0 {
                break;
            }
            if buf.len() + n > MAX_EDIT_FILE_BYTES {
                let _ = file.close().await;
                return Err(anyhow!("File exceeds 5 MB inline editor limit"));
            }
            buf.extend_from_slice(&chunk[..n]);
        }
        let _ = file.close().await;
        String::from_utf8(buf)
            .map_err(|_| anyhow!("File is binary or non-UTF8 and cannot be edited inline"))
    }

    /// Replace the contents of `path`. An existing file is only replaced once the new
    /// contents are completely on the server; if the write fails the old file is kept.
    pub async fn sftp_write_text(&self, path: &str, content: &str) -> Result<()> {
        let sftp = self.sftp_session().await?;
        let (pending, mut file) = begin_replace(&sftp, path)
            .await
            .with_context(|| format!("Failed to open {path} for writing"))?;
        let written = file
            .write_all(content.as_bytes())
            .await
            .map(|_| content.len() as u64)
            .map_err(anyhow::Error::from);
        finish_replace(&sftp, pending, file, written).await?;
        Ok(())
    }

    pub async fn sftp_upload_file(
        &self,
        local_path: &Path,
        remote_path: &str,
        progress_tx: Option<mpsc::UnboundedSender<SftpProgress>>,
    ) -> Result<u64> {
        self.sftp_upload_file_with_cancel(
            local_path,
            remote_path,
            Uuid::new_v4().to_string(),
            progress_tx,
            None,
        )
        .await
    }

    pub async fn sftp_upload_file_with_cancel(
        &self,
        local_path: &Path,
        remote_path: &str,
        transfer_id: String,
        progress_tx: Option<mpsc::UnboundedSender<SftpProgress>>,
        cancel: Option<CancellationToken>,
    ) -> Result<u64> {
        let meta = tokio::fs::metadata(local_path)
            .await
            .with_context(|| format!("Cannot stat local file {}", local_path.display()))?;
        let total = meta.len();
        let filename = local_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("upload")
            .to_string();

        let sftp = self.sftp_session().await?;
        let mut local = tokio::fs::File::open(local_path).await?;
        let (pending, mut remote) = begin_replace(&sftp, remote_path)
            .await
            .with_context(|| format!("Failed to create remote file {remote_path}"))?;

        let copied = stream_copy_with_progress(
            &mut local,
            &mut remote,
            TransferKind::Upload,
            &transfer_id,
            &filename,
            total,
            progress_tx.as_ref(),
            cancel.as_ref(),
        )
        .await;

        let transferred = finish_replace(&sftp, pending, remote, copied).await?;
        emit_done(
            progress_tx.as_ref(),
            transfer_id,
            TransferKind::Upload,
            filename,
            transferred,
            total,
        );
        Ok(transferred)
    }

    pub async fn sftp_download_file(
        &self,
        remote_path: &str,
        local_path: &Path,
        progress_tx: Option<mpsc::UnboundedSender<SftpProgress>>,
    ) -> Result<u64> {
        self.sftp_download_file_with_cancel(
            remote_path,
            local_path,
            Uuid::new_v4().to_string(),
            progress_tx,
            None,
        )
        .await
    }

    pub async fn sftp_download_file_with_cancel(
        &self,
        remote_path: &str,
        local_path: &Path,
        transfer_id: String,
        progress_tx: Option<mpsc::UnboundedSender<SftpProgress>>,
        cancel: Option<CancellationToken>,
    ) -> Result<u64> {
        let sftp = self.sftp_session().await?;
        let total = sftp
            .metadata(remote_path)
            .await
            .ok()
            .and_then(|m| m.size)
            .unwrap_or(0);
        let filename = Path::new(remote_path)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("download")
            .to_string();

        let mut remote = sftp
            .open(remote_path)
            .await
            .with_context(|| format!("Failed to open remote file {remote_path}"))?;
        // Download next to the destination and move it into place when complete, so a
        // failed or cancelled download never destroys a local file it was replacing.
        // A symlinked destination is followed, so the link itself stays in place.
        let target = resolve_local_download_target(local_path).await;
        let local_path = target.as_path();
        let existing = tokio::fs::metadata(local_path)
            .await
            .ok()
            .filter(|m| m.is_file());
        let partial_path = local_partial_path(local_path);
        let mut local = create_local_partial(&partial_path, existing.is_some())
            .await
            .with_context(|| format!("Failed to create local file {}", local_path.display()))?;

        let copied = stream_copy_with_progress(
            &mut remote,
            &mut local,
            TransferKind::Download,
            &transfer_id,
            &filename,
            total,
            progress_tx.as_ref(),
            cancel.as_ref(),
        )
        .await;

        let _ = remote.close().await;
        let flushed = local.flush().await;
        // Close the handle for certain before renaming or removing the file: Windows
        // refuses both while it is open.
        drop(local.into_std().await);
        let stored = match (copied, flushed) {
            (Ok(transferred), Ok(())) => {
                keep_local_permissions(&partial_path, existing.as_ref()).await;
                tokio::fs::rename(&partial_path, local_path)
                    .await
                    .map(|_| transferred)
                    .with_context(|| {
                        format!("Failed to move the download to {}", local_path.display())
                    })
            }
            (Err(err), _) => Err(err),
            (Ok(_), Err(err)) => Err(err.into()),
        };
        match stored {
            Ok(transferred) => {
                emit_done(
                    progress_tx.as_ref(),
                    transfer_id,
                    TransferKind::Download,
                    filename,
                    transferred,
                    transferred.max(total),
                );
                Ok(transferred)
            }
            Err(err) => {
                let _ = tokio::fs::remove_file(&partial_path).await;
                Err(err)
            }
        }
    }

    pub async fn sftp_mkdir(&self, path: &str) -> Result<()> {
        let sftp = self.sftp_session().await?;
        sftp.create_dir(path)
            .await
            .with_context(|| format!("Failed to create directory {path}"))?;
        Ok(())
    }

    pub async fn sftp_create_empty_file(&self, path: &str) -> Result<()> {
        let sftp = self.sftp_session().await?;
        // "New file" must never empty a file that already has that name.
        if sftp.symlink_metadata(path).await.is_ok() {
            return Err(anyhow!("{path} already exists"));
        }
        let file = sftp
            .open_with_flags(
                path,
                OpenFlags::CREATE | OpenFlags::EXCLUDE | OpenFlags::WRITE,
            )
            .await
            .with_context(|| format!("Failed to create file {path}"))?;
        file.close().await?;
        Ok(())
    }

    pub async fn sftp_rename(&self, old_path: &str, new_path: &str) -> Result<()> {
        let sftp = self.sftp_session().await?;
        sftp.rename(old_path, new_path)
            .await
            .with_context(|| format!("Failed to rename {old_path} to {new_path}"))?;
        Ok(())
    }

    pub async fn sftp_chmod(&self, path: &str, mode: u32) -> Result<()> {
        let sftp = self.sftp_session().await?;
        let attrs = FileAttributes {
            permissions: Some(mode & 0o7777),
            ..Default::default()
        };
        sftp.set_metadata(path, attrs)
            .await
            .with_context(|| format!("Failed to chmod {path} to {:o}", mode & 0o7777))?;
        Ok(())
    }

    /// Remove a directory only if it is empty. Unlike [`Self::sftp_delete`] this never
    /// falls back to a recursive `rm -rf`.
    pub async fn sftp_remove_empty_dir(&self, path: &str) -> Result<()> {
        let sftp = self.sftp_session().await?;
        sftp.remove_dir(path)
            .await
            .with_context(|| format!("Failed to remove directory {path} (it may not be empty)"))?;
        Ok(())
    }

    pub async fn sftp_delete(&self, path: &str, is_dir: bool) -> Result<()> {
        let sftp = self.sftp_session().await?;
        if is_dir {
            if sftp.remove_dir(path).await.is_err() {
                // Non-empty directories require recursive removal via remote shell
                let cmd = format!("rm -rf -- {}", posix_quote(path));
                self.exec_with(&cmd, remote_file_command_options())
                    .await?
                    .into_checked(&format!("Removing {path}"))?;
            }
        } else {
            sftp.remove_file(path)
                .await
                .with_context(|| format!("Failed to remove file {path}"))?;
        }
        Ok(())
    }

    pub async fn sftp_copy(&self, src: &str, dst: &str) -> Result<()> {
        let cmd = format!("cp -r -- {} {}", posix_quote(src), posix_quote(dst));
        self.exec_with(&cmd, remote_file_command_options())
            .await?
            .into_checked(&format!("Copying {src} to {dst}"))?;
        Ok(())
    }
}

/// `<dir>/.<name>.glyph-part-<random>` next to a local download destination.
fn local_partial_path(local_path: &Path) -> std::path::PathBuf {
    let name = local_path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "download".to_string());
    let suffix = &Uuid::new_v4().simple().to_string()[..8];
    local_path.with_file_name(format!(".{name}{PARTIAL_FILE_MARKER}{suffix}"))
}

/// The file a download replaces: a symlink is resolved to its target so the link
/// stays a link (as when the file was written in place). A dangling or
/// unresolvable link is left to the caller as given.
async fn resolve_local_download_target(local_path: &Path) -> std::path::PathBuf {
    match tokio::fs::symlink_metadata(local_path).await {
        Ok(meta) if meta.file_type().is_symlink() => tokio::fs::canonicalize(local_path)
            .await
            .unwrap_or_else(|_| local_path.to_path_buf()),
        _ => local_path.to_path_buf(),
    }
}

/// Create the partial file of a download. When it will replace an existing file
/// it is created owner-only on Unix, so the incoming data is never more readable
/// than the file it replaces; [`keep_local_permissions`] then applies the
/// original's mode. A brand-new download gets the default mode, as before.
async fn create_local_partial(
    partial_path: &Path,
    replaces_existing: bool,
) -> std::io::Result<tokio::fs::File> {
    let mut opts = tokio::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    if replaces_existing {
        opts.mode(0o600);
    }
    #[cfg(not(unix))]
    let _ = replaces_existing;
    opts.open(partial_path).await
}

/// Give a finished partial file the permissions of the file it replaces (Unix
/// only; on Windows the replaced file's read-only flag is left alone). On
/// failure the partial file keeps its owner-only mode.
async fn keep_local_permissions(partial_path: &Path, existing: Option<&std::fs::Metadata>) {
    #[cfg(unix)]
    if let Some(meta) = existing {
        let _ = tokio::fs::set_permissions(partial_path, meta.permissions()).await;
    }
    #[cfg(not(unix))]
    let _ = (partial_path, existing);
}

fn remote_file_command_options() -> ExecOptions {
    ExecOptions::default().with_timeout(Some(REMOTE_FILE_COMMAND_TIMEOUT))
}

/// How the destination of a replacing write is being produced.
enum ReplaceMode {
    /// Nothing existed at the destination. Written directly; removed again on failure.
    Fresh,
    /// An existing file is being replaced. Data goes to a temporary sibling that is
    /// renamed over the original only after it was written completely.
    Staged { permissions: Option<u32> },
    /// The existing file is overwritten in place because a sibling could not be used
    /// (folder not writable, or the file's owner/group could not be kept). Never deleted.
    InPlace,
}

struct PendingReplace {
    /// Path the data is written to.
    write_path: String,
    /// Path that must hold the data when the operation succeeds.
    final_path: String,
    mode: ReplaceMode,
}

fn is_no_such_file(err: &SftpError) -> bool {
    matches!(err, SftpError::Status(status) if status.status_code == StatusCode::NoSuchFile)
}

/// `dir/.name<marker><random>`, keeping the result within common file-name limits.
fn sibling_path(path: &str, marker: &str) -> String {
    let (dir, name) = match path.rfind('/') {
        Some(idx) => (&path[..=idx], &path[idx + 1..]),
        None => ("", path),
    };
    let mut keep = name.len().min(180);
    while !name.is_char_boundary(keep) {
        keep -= 1;
    }
    let suffix = &Uuid::new_v4().simple().to_string()[..8];
    format!("{dir}.{}{marker}{suffix}", &name[..keep])
}

/// Open the file a replacing write should go to. An existing destination is left
/// untouched until [`finish_replace`] succeeds, wherever the server allows that.
async fn begin_replace(sftp: &SftpSession, path: &str) -> Result<(PendingReplace, SftpFile)> {
    // Write through a symlink to its target, so the link is not replaced by a regular file.
    let mut final_path = path.to_string();
    if let Ok(meta) = sftp.symlink_metadata(path).await {
        if meta.is_symlink() {
            match sftp.canonicalize(path).await {
                Ok(real) => final_path = real,
                // Dangling or unresolvable link: write through it, never remove it.
                Err(_) => {
                    let file = sftp.create(path).await?;
                    return Ok((in_place(final_path), file));
                }
            }
        }
    }

    let existing = match sftp.metadata(final_path.as_str()).await {
        Ok(meta) => Some(meta),
        Err(err) if is_no_such_file(&err) => None,
        // Could not tell whether something is there: assume it is, and never delete it.
        Err(_) => {
            let file = sftp.create(final_path.as_str()).await?;
            return Ok((in_place(final_path), file));
        }
    };

    let Some(existing) = existing else {
        let file = sftp.create(final_path.as_str()).await?;
        let pending = PendingReplace {
            write_path: final_path.clone(),
            final_path,
            mode: ReplaceMode::Fresh,
        };
        return Ok((pending, file));
    };
    if existing.is_dir() {
        return Err(anyhow!("{final_path} is a directory"));
    }

    let temp_path = sibling_path(&final_path, PARTIAL_FILE_MARKER);
    let (flags, attrs) = staging_open_options(&existing);
    if let Ok(file) = sftp
        .open_with_flags_and_attributes(temp_path.as_str(), flags, attrs)
        .await
    {
        if keeps_owner(sftp, &temp_path, &existing).await {
            let pending = PendingReplace {
                write_path: temp_path,
                final_path,
                mode: ReplaceMode::Staged {
                    permissions: existing.permissions.map(|p| p & 0o7777),
                },
            };
            return Ok((pending, file));
        }
        let _ = file.close().await;
        let _ = sftp.remove_file(temp_path.as_str()).await;
    }

    let file = sftp.create(final_path.as_str()).await?;
    Ok((in_place(final_path), file))
}

/// How the staging file for a replacing write is opened: always a new file (never
/// an existing file or link with that name), and, when the original's mode is
/// known, readable by its owner only until [`commit_replace`] applies that mode.
/// Without this the new contents of, say, a 0600 file would sit in a file with
/// the server's default mode (usually 0644) for the whole transfer.
fn staging_open_options(existing: &FileAttributes) -> (OpenFlags, FileAttributes) {
    let flags = OpenFlags::CREATE | OpenFlags::EXCLUDE | OpenFlags::WRITE;
    let mut attrs = FileAttributes::empty();
    if existing.permissions.is_some() {
        attrs.permissions = Some(0o600);
    }
    (flags, attrs)
}

fn in_place(final_path: String) -> PendingReplace {
    PendingReplace {
        write_path: final_path.clone(),
        final_path,
        mode: ReplaceMode::InPlace,
    }
}

/// Renaming a new file over the original gives the result the new file's owner and
/// group. That is only acceptable when they match the original's (or can be made to):
/// otherwise, for example, a web server could lose access to a file edited by a member
/// of its group.
async fn keeps_owner(sftp: &SftpSession, temp_path: &str, existing: &FileAttributes) -> bool {
    let (Some(uid), Some(gid)) = (existing.uid, existing.gid) else {
        return true;
    };
    let same = |meta: &FileAttributes| meta.uid == Some(uid) && meta.gid == Some(gid);
    match sftp.metadata(temp_path).await {
        Ok(meta) if same(&meta) => return true,
        Ok(meta) if meta.uid.is_none() || meta.gid.is_none() => return true,
        Ok(_) => {}
        Err(_) => return false,
    }
    let attrs = FileAttributes {
        uid: Some(uid),
        gid: Some(gid),
        ..Default::default()
    };
    if sftp.set_metadata(temp_path, attrs).await.is_err() {
        return false;
    }
    sftp.metadata(temp_path).await.is_ok_and(|meta| same(&meta))
}

/// Complete a write started with [`begin_replace`]: close the file and, on success, put
/// it in place; on failure or cancellation, leave an existing destination as it was.
async fn finish_replace(
    sftp: &SftpSession,
    pending: PendingReplace,
    mut file: SftpFile,
    written: Result<u64>,
) -> Result<u64> {
    let stored = match written {
        Ok(n) => {
            let flushed = file.flush().await;
            let closed = file.close().await;
            flushed.and(closed).map(|_| n).map_err(anyhow::Error::from)
        }
        Err(err) => {
            let _ = file.close().await;
            Err(err)
        }
    };

    let err = match stored {
        Ok(n) => {
            commit_replace(sftp, &pending).await?;
            return Ok(n);
        }
        Err(err) => err,
    };
    match pending.mode {
        ReplaceMode::Fresh | ReplaceMode::Staged { .. } => {
            let _ = sftp.remove_file(pending.write_path.as_str()).await;
            Err(err)
        }
        ReplaceMode::InPlace => Err(err.context(format!(
            "{} was being overwritten in place (a temporary file next to it could not be used) and may now be incomplete",
            pending.final_path
        ))),
    }
}

async fn commit_replace(sftp: &SftpSession, pending: &PendingReplace) -> Result<()> {
    let ReplaceMode::Staged { permissions } = &pending.mode else {
        return Ok(());
    };
    let temp = pending.write_path.as_str();
    let dest = pending.final_path.as_str();

    if let Some(mode) = permissions {
        let attrs = FileAttributes {
            permissions: Some(*mode),
            ..Default::default()
        };
        let _ = sftp.set_metadata(temp, attrs).await;
    }

    // Some servers replace an existing file on rename. OpenSSH's sftp-server refuses,
    // so there the original is moved aside first and put back if the swap fails; at
    // every step a complete copy of either the old or the new file exists.
    if sftp.rename(temp, dest).await.is_ok() {
        return Ok(());
    }
    let backup = sibling_path(dest, BACKUP_FILE_MARKER);
    if let Err(err) = sftp.rename(dest, backup.as_str()).await {
        let _ = sftp.remove_file(temp).await;
        return Err(anyhow!(
            "Could not replace {dest}: {err}. The existing file was left unchanged."
        ));
    }
    match sftp.rename(temp, dest).await {
        Ok(()) => {
            let _ = sftp.remove_file(backup.as_str()).await;
            Ok(())
        }
        Err(err) => {
            let restored = sftp.rename(backup.as_str(), dest).await;
            let _ = sftp.remove_file(temp).await;
            match restored {
                Ok(()) => Err(anyhow!(
                    "Could not move the new file into place at {dest}: {err}. The existing file was left unchanged."
                )),
                Err(restore_err) => Err(anyhow!(
                    "Could not move the new file into place at {dest}: {err}. The previous file is preserved as {backup} (restoring it failed: {restore_err})."
                )),
            }
        }
    }
}

/// Stream a file directly between two independent SSH/SFTP sessions without
/// buffering the entire payload on disk locally.
pub async fn sftp_transfer_between_sessions(
    src: &SshSession,
    src_path: &str,
    dst: &SshSession,
    dst_path: &str,
    transfer_id: String,
    progress_tx: Option<mpsc::UnboundedSender<SftpProgress>>,
    cancel: Option<CancellationToken>,
) -> Result<u64> {
    let src_sftp = src.sftp_session().await?;
    let dst_sftp = dst.sftp_session().await?;
    let total = src_sftp
        .metadata(src_path)
        .await
        .ok()
        .and_then(|m| m.size)
        .unwrap_or(0);
    let filename = Path::new(src_path)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("remote_copy")
        .to_string();

    let mut src_file = src_sftp
        .open(src_path)
        .await
        .with_context(|| format!("Failed to open source remote file {src_path}"))?;
    let (pending, mut dst_file) = begin_replace(&dst_sftp, dst_path)
        .await
        .with_context(|| format!("Failed to create destination remote file {dst_path}"))?;

    let copied = stream_copy_with_progress(
        &mut src_file,
        &mut dst_file,
        TransferKind::RemoteCopy,
        &transfer_id,
        &filename,
        total,
        progress_tx.as_ref(),
        cancel.as_ref(),
    )
    .await;

    let _ = src_file.close().await;
    let transferred = finish_replace(&dst_sftp, pending, dst_file, copied).await?;
    emit_done(
        progress_tx.as_ref(),
        transfer_id,
        TransferKind::RemoteCopy,
        filename,
        transferred,
        transferred.max(total),
    );
    Ok(transferred)
}

#[allow(clippy::too_many_arguments)]
async fn stream_copy_with_progress<R, W>(
    reader: &mut R,
    writer: &mut W,
    kind: TransferKind,
    transfer_id: &str,
    filename: &str,
    expected_total: u64,
    progress_tx: Option<&mpsc::UnboundedSender<SftpProgress>>,
    cancel: Option<&CancellationToken>,
) -> Result<u64>
where
    R: tokio::io::AsyncRead + Unpin,
    W: tokio::io::AsyncWrite + Unpin,
{
    let mut buf = vec![0u8; TRANSFER_CHUNK_BYTES];
    let mut transferred = 0u64;
    // Raced against every read and write so a stalled connection cannot keep a cancelled
    // transfer alive.
    let cancelled = async {
        match cancel {
            Some(token) => token.cancelled().await,
            None => std::future::pending().await,
        }
    };
    tokio::pin!(cancelled);
    loop {
        if cancel.is_some_and(CancellationToken::is_cancelled) {
            return Err(anyhow!("Transfer cancelled"));
        }
        let n = tokio::select! {
            _ = &mut cancelled => return Err(anyhow!("Transfer cancelled")),
            read = reader.read(&mut buf) => read?,
        };
        if n == 0 {
            break;
        }
        tokio::select! {
            _ = &mut cancelled => return Err(anyhow!("Transfer cancelled")),
            wrote = writer.write_all(&buf[..n]) => wrote?,
        }
        transferred += n as u64;
        if let Some(tx) = progress_tx {
            let _ = tx.send(SftpProgress {
                transfer_id: transfer_id.to_string(),
                kind,
                filename: filename.to_string(),
                transferred,
                total: expected_total.max(transferred).max(1),
            });
        }
    }
    Ok(transferred)
}

fn emit_done(
    progress_tx: Option<&mpsc::UnboundedSender<SftpProgress>>,
    transfer_id: String,
    kind: TransferKind,
    filename: String,
    transferred: u64,
    total: u64,
) {
    if let Some(tx) = progress_tx {
        let _ = tx.send(SftpProgress {
            transfer_id,
            kind,
            filename,
            transferred,
            total,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn staging_file_is_new_and_owner_only_when_mode_is_known() {
        let existing = FileAttributes {
            permissions: Some(0o100600),
            ..Default::default()
        };
        let (flags, attrs) = staging_open_options(&existing);
        assert!(flags.contains(OpenFlags::CREATE | OpenFlags::EXCLUDE | OpenFlags::WRITE));
        assert!(!flags.contains(OpenFlags::TRUNCATE));
        assert_eq!(attrs.permissions, Some(0o600));

        // Unknown original mode: nothing to restore later, so no mode is forced.
        let (flags, attrs) = staging_open_options(&FileAttributes::default());
        assert!(flags.contains(OpenFlags::EXCLUDE));
        assert_eq!(attrs.permissions, None);
    }

    fn local_temp_dir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("glyph_sftp_{tag}_{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[tokio::test]
    async fn local_partial_is_created_new() {
        let dir = local_temp_dir("partial_new");
        let partial = dir.join(".x.glyph-part-1");
        std::fs::write(&partial, b"old").unwrap();
        // Never opens (or truncates) something already at that name.
        assert!(create_local_partial(&partial, true).await.is_err());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn download_keeps_mode_and_symlink_of_replaced_file() {
        use std::os::unix::fs::PermissionsExt;
        let dir = local_temp_dir("keep_mode");
        let real = dir.join("secret.env");
        std::fs::write(&real, b"old").unwrap();
        std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o600)).unwrap();
        let link = dir.join("link.env");
        std::os::unix::fs::symlink(&real, &link).unwrap();

        let target = resolve_local_download_target(&link).await;
        assert_eq!(target, std::fs::canonicalize(&real).unwrap());

        let partial = local_partial_path(&target);
        let file = create_local_partial(&partial, true).await.unwrap();
        drop(file);
        assert_eq!(
            std::fs::metadata(&partial).unwrap().permissions().mode() & 0o777,
            0o600
        );
        std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o640)).unwrap();
        let existing_640 = std::fs::metadata(&target).unwrap();
        keep_local_permissions(&partial, Some(&existing_640)).await;
        std::fs::rename(&partial, &target).unwrap();
        assert_eq!(
            std::fs::metadata(&real).unwrap().permissions().mode() & 0o777,
            0o640
        );
        assert!(std::fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink());
        let _ = std::fs::remove_dir_all(dir);
    }
}
