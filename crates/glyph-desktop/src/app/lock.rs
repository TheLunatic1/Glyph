//! The app lock: which messages may act while it is on, what locking clears,
//! and what the lock screen says after a wrong passcode.

use super::*;

/// Messages that come from the user working with the app. While the app lock is
/// on only the lock screen is drawn, but keyboard shortcuts, file drops and
/// events already in the queue still arrive; none of them may act.
/// Results of work started before locking are not listed: they only finish it.
pub(crate) fn blocked_while_locked(msg: &Message) -> bool {
    matches!(
        msg,
        Message::Manager(_)
            | Message::Modal(_)
            | Message::Sidebar(..)
            | Message::Dashboard(..)
            | Message::Terminal(..)
            | Message::Sftp(..)
            | Message::Commands(..)
            | Message::Secrets(..)
            | Message::Tunnels(..)
            | Message::Containers(..)
            | Message::Vnc(..)
            | Message::FileHovered(_)
            | Message::FileDropped(..)
            | Message::TogglePalette
            | Message::ToggleLogger
            | Message::GlobalEscape(_)
            | Message::SaveShortcut(_)
            | Message::PaletteKeyNav(_)
            | Message::Palette(_)
            | Message::Logger(_)
            | Message::HostModalAction(_)
            | Message::QuickTerminal(..)
            | Message::Update(_)
            | Message::TitleBar(..)
            | Message::ServerWindow(..)
            | Message::WindowConfirm(..)
            | Message::SftpUploadPicked(..)
            | Message::SftpDownloadSavePicked(..)
    )
}

/// What the lock screen says after a passcode attempt that did not unlock.
pub(crate) fn lock_attempt_message(attempt: &glyph_core::models::AppLockAttempt) -> Option<String> {
    use glyph_core::models::AppLockAttempt;
    let wait = |secs: u64| {
        if secs >= 120 {
            format!("{} minutes", secs.div_ceil(60))
        } else {
            format!("{secs} seconds")
        }
    };
    match attempt {
        AppLockAttempt::Unlocked => None,
        AppLockAttempt::Wrong { retry_after_secs } if *retry_after_secs == 0 => {
            Some("Wrong passcode.".to_string())
        }
        AppLockAttempt::Wrong { retry_after_secs } => Some(format!(
            "Wrong passcode. Try again in {}.",
            wait(*retry_after_secs)
        )),
        AppLockAttempt::Throttled { retry_after_secs } => Some(format!(
            "Too many wrong attempts. Try again in {}.",
            wait(*retry_after_secs)
        )),
    }
}

impl GlyphApp {
    /// Runs once whenever the app lock engages, whichever path engaged it.
    pub(super) fn on_locked(&mut self) {
        self.cancel_pending_connect("app locked");
        if matches!(self.modal, Some(ManagerModal::Connecting(_))) {
            self.modal = None;
        }
        self.palette.open = false;
        self.palette.query.clear();
        self.logger.close_panel();
        self.lock_screen.input.clear();
        self.lock_screen.busy = false;
        // Passwords and keys typed into a form or dialog do not stay behind
        // the lock screen. The rest of each form is kept.
        if let Some(modal) = &mut self.modal {
            modal.scrub_secrets();
        }
        if let Some(modal) = &mut self.host_modal {
            modal.scrub_secrets();
        }
        if let Some(form) = &mut self.form {
            form.scrub_secrets();
        }
        for srv in self.server_windows.values_mut() {
            srv.secrets.clear_bundle_passwords();
            srv.secrets.new_value = String::new();
            srv.secrets.show_value = false;
            srv.vnc.password = String::new();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn user_actions_are_blocked_while_locked_but_the_lock_screen_works() {
        let wid = window::Id::unique();
        let blocked = [
            Message::TogglePalette,
            Message::ToggleLogger,
            Message::GlobalEscape(window::Id::unique()),
            Message::SaveShortcut(window::Id::unique()),
            Message::PaletteKeyNav(true),
            Message::FileHovered(wid),
            Message::FileDropped(wid, PathBuf::from("x")),
            Message::Manager(ManagerMsg::ConnectServer("s".to_string())),
            Message::Modal(ModalMsg::ConnectingRetry),
            Message::ServerWindow(wid, ServerWindowMsg::Reconnect),
            Message::WindowConfirm(wid, ConfirmChoice::Primary),
            Message::SftpUploadPicked(wid, Vec::new()),
            Message::SftpDownloadSavePicked(wid, "/x".to_string(), None),
        ];
        for m in &blocked {
            assert!(blocked_while_locked(m), "{m:?} must not act while locked");
        }
        let allowed = [
            Message::Tick,
            Message::UserActivity,
            Message::LockScreen(crate::ui::lock_screen::LockScreenMsg::Submit),
            Message::AppLockChecked(Ok(glyph_core::models::AppLockAttempt::Unlocked)),
            Message::WindowCloseRequested(wid),
            Message::WindowFocused(wid),
            Message::ClipboardClearDue(1),
        ];
        for m in &allowed {
            assert!(!blocked_while_locked(m), "{m:?} must still be handled");
        }
    }

    #[test]
    fn lock_screen_reports_wrong_passcodes_and_waits() {
        use glyph_core::models::AppLockAttempt;
        assert_eq!(lock_attempt_message(&AppLockAttempt::Unlocked), None);
        assert_eq!(
            lock_attempt_message(&AppLockAttempt::Wrong {
                retry_after_secs: 0
            })
            .as_deref(),
            Some("Wrong passcode.")
        );
        assert_eq!(
            lock_attempt_message(&AppLockAttempt::Wrong {
                retry_after_secs: 30
            })
            .as_deref(),
            Some("Wrong passcode. Try again in 30 seconds.")
        );
        assert_eq!(
            lock_attempt_message(&AppLockAttempt::Throttled {
                retry_after_secs: 301
            })
            .as_deref(),
            Some("Too many wrong attempts. Try again in 6 minutes.")
        );
    }

    #[test]
    fn lock_wait_switches_to_minutes_at_two_minutes() {
        use glyph_core::models::AppLockAttempt;
        assert_eq!(
            lock_attempt_message(&AppLockAttempt::Throttled {
                retry_after_secs: 119
            })
            .as_deref(),
            Some("Too many wrong attempts. Try again in 119 seconds.")
        );
        assert_eq!(
            lock_attempt_message(&AppLockAttempt::Wrong {
                retry_after_secs: 120
            })
            .as_deref(),
            Some("Wrong passcode. Try again in 2 minutes.")
        );
    }

    #[test]
    fn window_bookkeeping_and_results_are_not_blocked_while_locked() {
        let wid = window::Id::unique();
        for m in [
            Message::WindowOpened(wid),
            Message::WindowUnfocused(wid),
            Message::WindowResized(wid, Size::new(10.0, 10.0)),
            Message::FilesHoveredLeft(wid),
            Message::LocalApiStarted(Ok(1)),
            Message::SshKeyStored(Err("x".to_string())),
            Message::ImportDecoded(Err("x".to_string())),
        ] {
            assert!(!blocked_while_locked(&m), "{m:?} must still be handled");
        }
    }
}
