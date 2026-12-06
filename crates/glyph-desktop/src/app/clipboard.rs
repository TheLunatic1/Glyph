//! The system clipboard, and clearing a copied secret after a while.

use super::*;

/// How long a copied secret may stay on the clipboard.
pub(super) const CLIPBOARD_SECRET_SECS: u64 = 30;

thread_local! {
    // One clipboard handle for the life of the UI thread. On X11 and Wayland the
    // copied text only exists while its owner does, so a handle per call lost it.
    static CLIPBOARD: std::cell::RefCell<Option<arboard::Clipboard>> =
        const { std::cell::RefCell::new(None) };
}

fn with_clipboard<R>(f: impl FnOnce(&mut arboard::Clipboard) -> Option<R>) -> Option<R> {
    CLIPBOARD.with(|cell| {
        let mut slot = cell.borrow_mut();
        if slot.is_none() {
            match arboard::Clipboard::new() {
                Ok(cb) => *slot = Some(cb),
                Err(e) => log::warn!("Clipboard unavailable: {e}"),
            }
        }
        slot.as_mut().and_then(f)
    })
}

/// True when the text is on the clipboard now.
pub(crate) fn clipboard_set(txt: String) -> bool {
    with_clipboard(|cb| cb.set_text(txt).ok()).is_some()
}

/// Like [`clipboard_set`], and asks the system not to keep the text in its
/// clipboard history or sync it to other devices, where that can be asked.
pub(crate) fn clipboard_set_secret(txt: String) -> bool {
    with_clipboard(|cb| {
        #[cfg(target_os = "windows")]
        {
            use arboard::SetExtWindows;
            cb.set()
                .exclude_from_history()
                .exclude_from_cloud()
                .text(txt)
                .ok()
        }
        #[cfg(target_os = "macos")]
        {
            use arboard::SetExtApple;
            cb.set().exclude_from_history().text(txt).ok()
        }
        #[cfg(target_os = "linux")]
        {
            use arboard::SetExtLinux;
            cb.set().exclude_from_history().text(txt).ok()
        }
        #[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
        {
            cb.set_text(txt).ok()
        }
    })
    .is_some()
}

pub(crate) fn clipboard_get() -> Option<String> {
    with_clipboard(|cb| cb.get_text().ok())
}

/// Identifies clipboard text without keeping the text itself around.
pub(crate) fn clipboard_fingerprint(text: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    text.hash(&mut h);
    h.finish()
}

/// Whether a clipboard that now holds `current` should be cleared for a secret
/// with fingerprint `secret`: only when the user has not copied something else.
pub(crate) fn should_clear_clipboard(current: Option<&str>, secret: u64) -> bool {
    current.is_some_and(|t| clipboard_fingerprint(t) == secret)
}

fn clipboard_clear_if_unchanged(secret: u64) -> bool {
    let current = clipboard_get();
    if should_clear_clipboard(current.as_deref(), secret) {
        with_clipboard(|cb| cb.clear().ok()).is_some()
    } else {
        false
    }
}

impl GlyphApp {
    /// The time a copied secret may stay on the clipboard is up.
    pub(super) fn on_clipboard_clear_due(&mut self, generation: u64) -> Task<Message> {
        if let Some((gen, hash)) = self.clipboard_secret {
            if gen == generation {
                self.clipboard_secret = None;
                // The "Copied" mark goes away with the clipboard content.
                for srv in self.server_windows.values_mut() {
                    srv.secrets.copied_id = None;
                }
                if clipboard_clear_if_unchanged(hash) {
                    self.logger.push(
                        LogLevel::Info,
                        "Clipboard",
                        "Cleared the copied secret from the clipboard",
                    );
                }
            }
        }
        Task::none()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copied_secret_is_cleared_only_if_still_on_the_clipboard() {
        let secret = clipboard_fingerprint("hunter2");
        assert!(should_clear_clipboard(Some("hunter2"), secret));
        // The user copied something else in the meantime: leave it alone.
        assert!(!should_clear_clipboard(Some("something else"), secret));
        assert!(!should_clear_clipboard(Some(""), secret));
        // Clipboard empty or holding an image.
        assert!(!should_clear_clipboard(None, secret));
    }

    #[test]
    fn clipboard_fingerprint_is_stable_and_tells_texts_apart() {
        assert_eq!(clipboard_fingerprint("abc"), clipboard_fingerprint("abc"));
        assert_ne!(clipboard_fingerprint("abc"), clipboard_fingerprint("abd"));
        assert_ne!(clipboard_fingerprint("abc"), clipboard_fingerprint("abc "));
    }
}
