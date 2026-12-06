use anyhow::{anyhow, Context, Result};
use chrono::Utc;
use directories::BaseDirs;
use serde_json::json;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Output is written through a buffer and pushed to disk at most this often, so a busy
/// session does not cost one write per network packet. Buffered output of a session that
/// went idle is pushed by [`SessionRecorder::flush_if_due`], which the owner calls
/// periodically.
const FLUSH_INTERVAL: Duration = Duration::from_millis(500);

pub fn default_logs_dir() -> Result<PathBuf> {
    if let Some(base) = BaseDirs::new() {
        return Ok(base.home_dir().join(".glyph").join("logs"));
    }
    if let Ok(home) = std::env::var("HOME").or_else(|_| std::env::var("USERPROFILE")) {
        return Ok(PathBuf::from(home).join(".glyph").join("logs"));
    }
    Err(anyhow!(
        "Unable to resolve home directory for ~/.glyph/logs"
    ))
}

fn sanitize_label(label: &str) -> String {
    let s: String = label
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .take(48)
        .collect();
    if s.is_empty() {
        "glyph_session".to_string()
    } else {
        s
    }
}

/// Creates a new transcript file that only the current user can read (0600 on Unix; on
/// Windows the file inherits the permissions of the user's profile directory). Never
/// overwrites: if the name is taken a numeric suffix is added.
fn create_private_file(dir: &Path, stem: &str, extension: &str) -> Result<(PathBuf, File)> {
    for attempt in 0..1000u32 {
        let name = if attempt == 0 {
            format!("{stem}.{extension}")
        } else {
            format!("{stem}-{attempt}.{extension}")
        };
        let path = dir.join(name);
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        match options.open(&path) {
            Ok(file) => return Ok((path, file)),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => {
                return Err(e).with_context(|| format!("Failed to create {}", path.display()))
            }
        }
    }
    Err(anyhow!(
        "Could not find a free file name for {stem}.{extension} in {}",
        dir.display()
    ))
}

/// Length of the longest prefix of `bytes` that does not end in the middle of a UTF-8
/// character. Bytes that can never become valid are left in the prefix (and recorded as
/// U+FFFD); only a genuinely incomplete trailing character is held back.
fn complete_utf8_prefix_len(bytes: &[u8]) -> usize {
    let mut valid_up_to = 0;
    let mut rest = bytes;
    loop {
        match std::str::from_utf8(rest) {
            Ok(_) => return bytes.len(),
            Err(e) => {
                valid_up_to += e.valid_up_to();
                match e.error_len() {
                    // Unexpected end of input: the tail may be completed by the next chunk.
                    None => return valid_up_to,
                    Some(bad) => {
                        valid_up_to += bad;
                        rest = &bytes[valid_up_to..];
                    }
                }
            }
        }
    }
}

/// Live terminal session recorder writing standard **asciinema v2** `.cast` recordings.
pub struct SessionRecorder {
    path: PathBuf,
    writer: BufWriter<File>,
    started_at: Instant,
    last_flush: Instant,
    /// Trailing bytes of the previous chunk that end in the middle of a UTF-8 character.
    pending: Vec<u8>,
    size: (u32, u32),
}

impl SessionRecorder {
    /// Starts a recording. `cols` and `rows` must be the real size of the terminal being
    /// recorded; report later changes with [`SessionRecorder::record_resize`].
    pub fn start(session_label: &str, cols: u32, rows: u32) -> Result<Self> {
        let dir = default_logs_dir()?;
        Self::start_in_dir(&dir, session_label, cols, rows)
    }

    pub fn start_in_dir(dir: &Path, session_label: &str, cols: u32, rows: u32) -> Result<Self> {
        fs::create_dir_all(dir)
            .with_context(|| format!("Failed to create log directory {}", dir.display()))?;
        let ts = Utc::now().format("%Y%m%d_%H%M%S");
        let safe = sanitize_label(session_label);
        let (path, file) = create_private_file(dir, &format!("{safe}_{ts}"), "cast")
            .context("Failed to create recording")?;
        let mut writer = BufWriter::new(file);

        let size = (cols.max(10), rows.max(4));
        let header = json!({
            "version": 2,
            "width": size.0,
            "height": size.1,
            "timestamp": Utc::now().timestamp(),
            "title": session_label,
        });
        writeln!(writer, "{header}")?;
        writer.flush()?;

        let now = Instant::now();
        Ok(Self {
            path,
            writer,
            started_at: now,
            last_flush: now,
            pending: Vec::new(),
            size,
        })
    }

    pub fn record_output(&mut self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        // A multi-byte character can be split across two network chunks; decoding each
        // chunk on its own would record both halves as U+FFFD.
        let mut data = std::mem::take(&mut self.pending);
        data.extend_from_slice(bytes);
        let complete = complete_utf8_prefix_len(&data);
        self.pending = data.split_off(complete);
        if data.is_empty() {
            return;
        }
        let text = String::from_utf8_lossy(&data);
        self.write_event("o", &text);
    }

    /// Records a change of the terminal size (asciicast `"r"` event) so full-screen
    /// programs replay at the size they were drawn for.
    pub fn record_resize(&mut self, cols: u32, rows: u32) {
        let size = (cols.max(1), rows.max(1));
        if size == self.size {
            return;
        }
        self.size = size;
        self.write_event("r", &format!("{}x{}", size.0, size.1));
    }

    fn write_event(&mut self, code: &str, data: &str) {
        let elapsed = self.started_at.elapsed().as_secs_f64();
        let ev = json!([elapsed, code, data]);
        if writeln!(self.writer, "{ev}").is_ok() {
            self.flush_if_due();
        }
    }

    /// Writes buffered output to disk if it has waited at least [`FLUSH_INTERVAL`] since
    /// the last flush. Call this periodically (the desktop app does so on its tick) so the
    /// end of a burst of output reaches the file even when the session then goes idle.
    pub fn flush_if_due(&mut self) {
        if self.writer.buffer().is_empty() {
            return;
        }
        if self.last_flush.elapsed() >= FLUSH_INTERVAL {
            let _ = self.writer.flush();
            self.last_flush = Instant::now();
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for SessionRecorder {
    fn drop(&mut self) {
        // Bytes still held back never became a complete character.
        let tail = std::mem::take(&mut self.pending);
        if !tail.is_empty() {
            let text = String::from_utf8_lossy(&tail).into_owned();
            self.write_event("o", &text);
        }
        let _ = self.writer.flush();
    }
}

pub fn export_plain_log(session_label: &str, content: &str) -> Result<PathBuf> {
    let dir = default_logs_dir()?;
    export_plain_log_in_dir(&dir, session_label, content)
}

pub fn export_plain_log_in_dir(dir: &Path, session_label: &str, content: &str) -> Result<PathBuf> {
    fs::create_dir_all(dir)
        .with_context(|| format!("Failed to create log directory {}", dir.display()))?;
    let ts = Utc::now().format("%Y%m%d_%H%M%S");
    let safe = sanitize_label(session_label);
    let (path, mut file) = create_private_file(dir, &format!("{safe}_{ts}"), "log")
        .context("Failed to create plain transcript")?;
    file.write_all(content.as_bytes())
        .with_context(|| format!("Failed to write plain transcript {}", path.display()))?;
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "glyph_rec_{tag}_{}_{}",
            std::process::id(),
            Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ))
    }

    fn read_events(path: &Path) -> (serde_json::Value, Vec<serde_json::Value>) {
        let cast_txt = fs::read_to_string(path).unwrap();
        let mut lines = cast_txt.lines();
        let header = serde_json::from_str(lines.next().unwrap()).unwrap();
        let events = lines.map(|l| serde_json::from_str(l).unwrap()).collect();
        (header, events)
    }

    #[test]
    fn asciinema_cast_and_plain_log_export_work() {
        let dir = temp_dir("basic");
        let mut rec = SessionRecorder::start_in_dir(&dir, "prod@web:22", 100, 32).unwrap();
        rec.record_output(b"hello glyph\r\n");
        let cast_path = rec.path().to_path_buf();
        drop(rec);

        let (header, events) = read_events(&cast_path);
        assert_eq!(header["version"], 2);
        assert_eq!(header["width"], 100);
        assert_eq!(header["height"], 32);

        assert_eq!(events[0][1], "o");
        assert_eq!(events[0][2], "hello glyph\r\n");

        let log_path = export_plain_log_in_dir(&dir, "prod@web", "line1\nline2").unwrap();
        assert_eq!(fs::read_to_string(log_path).unwrap(), "line1\nline2");

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn multibyte_characters_split_across_chunks_are_not_corrupted() {
        let dir = temp_dir("utf8");
        let mut rec = SessionRecorder::start_in_dir(&dir, "utf8", 80, 24).unwrap();
        let text = "naïve 日本語 \u{1f600} done";
        // Feed one byte at a time: every multi-byte character is split.
        for b in text.as_bytes() {
            rec.record_output(std::slice::from_ref(b));
        }
        // And a split in the middle of a 4-byte character with text on both sides.
        let emoji = "a\u{1f600}b".as_bytes();
        rec.record_output(&emoji[..3]);
        rec.record_output(&emoji[3..]);
        let path = rec.path().to_path_buf();
        drop(rec);

        let (_, events) = read_events(&path);
        let replay: String = events
            .iter()
            .filter(|e| e[1] == "o")
            .map(|e| e[2].as_str().unwrap().to_string())
            .collect();
        assert_eq!(replay, format!("{text}a\u{1f600}b"));
        assert!(!replay.contains('\u{fffd}'));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn invalid_bytes_are_recorded_as_replacement_and_do_not_stall_output() {
        let dir = temp_dir("bad");
        let mut rec = SessionRecorder::start_in_dir(&dir, "bad", 80, 24).unwrap();
        rec.record_output(b"ok\xffmore");
        // A lone lead byte at the very end is flushed when the recording stops.
        rec.record_output(b"tail\xe6");
        let path = rec.path().to_path_buf();
        drop(rec);

        let (_, events) = read_events(&path);
        let replay: String = events
            .iter()
            .map(|e| e[2].as_str().unwrap().to_string())
            .collect();
        assert_eq!(replay, "ok\u{fffd}moretail\u{fffd}");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn idle_output_reaches_disk_on_flush_if_due() {
        let dir = temp_dir("idle");
        let mut rec = SessionRecorder::start_in_dir(&dir, "idle", 80, 24).unwrap();
        // Written right after the header flush, so it normally stays in the buffer.
        rec.record_output(b"last words");
        let path = rec.path().to_path_buf();

        // No further output arrives; the periodic call still pushes it to disk.
        std::thread::sleep(FLUSH_INTERVAL + Duration::from_millis(50));
        rec.flush_if_due();
        let (_, events) = read_events(&path);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0][2], "last words");

        drop(rec);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn real_size_and_resizes_are_recorded() {
        let dir = temp_dir("resize");
        let mut rec = SessionRecorder::start_in_dir(&dir, "resize", 132, 43).unwrap();
        rec.record_output(b"a");
        rec.record_resize(132, 43); // unchanged: no event
        rec.record_resize(200, 60);
        rec.record_output(b"b");
        let path = rec.path().to_path_buf();
        drop(rec);

        let (header, events) = read_events(&path);
        assert_eq!(header["width"], 132);
        assert_eq!(header["height"], 43);
        let kinds: Vec<&str> = events.iter().map(|e| e[1].as_str().unwrap()).collect();
        assert_eq!(kinds, vec!["o", "r", "o"]);
        assert_eq!(events[1][2], "200x60");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn recordings_started_in_the_same_second_do_not_overwrite_each_other() {
        let dir = temp_dir("unique");
        let recs: Vec<SessionRecorder> = (0..4)
            .map(|_| SessionRecorder::start_in_dir(&dir, "same", 80, 24).unwrap())
            .collect();
        let mut paths: Vec<PathBuf> = recs.iter().map(|r| r.path().to_path_buf()).collect();
        paths.sort();
        paths.dedup();
        assert_eq!(paths.len(), 4);
        drop(recs);
        let _ = fs::remove_dir_all(dir);
    }

    #[cfg(unix)]
    #[test]
    fn transcripts_are_private_to_the_user() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_dir("mode");
        let rec = SessionRecorder::start_in_dir(&dir, "mode", 80, 24).unwrap();
        let mode = fs::metadata(rec.path()).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let log = export_plain_log_in_dir(&dir, "mode", "x").unwrap();
        let mode = fs::metadata(log).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn utf8_prefix_holds_back_only_incomplete_tails() {
        assert_eq!(complete_utf8_prefix_len(b"abc"), 3);
        assert_eq!(complete_utf8_prefix_len("é".as_bytes()), 2);
        assert_eq!(complete_utf8_prefix_len(&"é".as_bytes()[..1]), 0);
        assert_eq!(complete_utf8_prefix_len(&"a\u{1f600}".as_bytes()[..3]), 1);
        // Invalid byte in the middle is not held back.
        assert_eq!(complete_utf8_prefix_len(b"a\xffb"), 3);
        assert_eq!(complete_utf8_prefix_len(b"a\xff\xe6"), 2);
    }
}
