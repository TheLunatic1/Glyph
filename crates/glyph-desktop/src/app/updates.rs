//! Checking for, downloading and installing new Glyph releases.

use super::*;

pub(super) fn startup_update_check_task() -> Task<Message> {
    Task::perform(
        async {
            tokio::time::sleep(Duration::from_secs(4)).await;
            fetch_latest_release("TheLunatic1/Glyph", None)
                .await
                .map_err(|e| e.to_string())
        },
        |result| Message::DesktopUpdateChecked {
            silent: true,
            result,
        },
    )
}

static DOWNLOAD_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// True when an event of download `id` belongs to the running download. A
/// cancelled or replaced download can still report late; that report must
/// not touch the state of the download that runs now.
pub(super) fn is_current_download(current: Option<u64>, id: u64) -> bool {
    current == Some(id)
}

impl GlyphApp {
    pub(super) fn trigger_manual_update_check(&mut self) -> Task<Message> {
        if matches!(
            self.updater.stage,
            UpdateStage::Checking | UpdateStage::Downloading | UpdateStage::Installing
        ) {
            return Task::none();
        }
        self.updater.stage = UpdateStage::Checking;
        self.updater.error = None;
        Task::perform(
            async move {
                fetch_latest_release("TheLunatic1/Glyph", None)
                    .await
                    .map_err(|e| e.to_string())
            },
            |result| Message::DesktopUpdateChecked {
                silent: false,
                result,
            },
        )
    }

    pub(super) fn on_desktop_update_checked(
        &mut self,
        silent: bool,
        result: Result<ReleaseInfo, String>,
    ) -> Task<Message> {
        if matches!(
            self.updater.stage,
            UpdateStage::Downloading | UpdateStage::Downloaded | UpdateStage::Installing
        ) {
            return Task::none();
        }
        match result {
            Ok(rel) => {
                let newer = is_newer_version(APP_VERSION, &rel.version);
                if newer {
                    self.logger.push(
                        LogLevel::Info,
                        "Updater",
                        format!("Update available: Glyph v{}", rel.version),
                    );
                } else if !silent {
                    self.logger.push(
                        LogLevel::Success,
                        "Updater",
                        format!("Glyph v{APP_VERSION} is up to date"),
                    );
                }
                self.updater.info = Some(rel);
                self.updater.error = None;
                if newer {
                    self.updater.stage = UpdateStage::Available;
                    self.updater.banner_dismissed = false;
                } else {
                    self.updater.stage = if silent {
                        UpdateStage::Idle
                    } else {
                        UpdateStage::UpToDate
                    };
                }
            }
            Err(e) => {
                if silent {
                    log::warn!("Silent update check failed: {e}");
                    self.logger.push(
                        LogLevel::Warning,
                        "Updater",
                        format!("Background update check failed: {e}"),
                    );
                    if self.updater.stage == UpdateStage::Checking {
                        self.updater.stage = UpdateStage::Idle;
                    }
                } else {
                    self.logger.push(
                        LogLevel::Error,
                        "Updater",
                        format!("Update check failed: {e}"),
                    );
                    self.updater.stage = UpdateStage::Error;
                    self.updater.error = Some(e);
                }
            }
        }
        Task::none()
    }

    pub(super) fn handle_update_msg(&mut self, msg: UpdateMsg) -> Task<Message> {
        match msg {
            UpdateMsg::OpenModal => {
                self.updater.modal_open = true;
                Task::none()
            }
            UpdateMsg::CloseModal => {
                if self.updater.stage != UpdateStage::Installing {
                    self.updater.modal_open = false;
                }
                Task::none()
            }
            UpdateMsg::DismissBanner => {
                self.updater.banner_dismissed = true;
                Task::none()
            }
            UpdateMsg::StartDownload => self.start_update_download(),
            UpdateMsg::CancelDownload => {
                if let Some((_, tok)) = self.update_cancel.take() {
                    tok.cancel();
                    self.logger
                        .push(LogLevel::Warning, "Updater", "Update download cancelled");
                }
                self.updater.progress = None;
                self.updater.stage = if self.updater.info.is_some() {
                    UpdateStage::Available
                } else {
                    UpdateStage::Idle
                };
                Task::none()
            }
            UpdateMsg::InstallNow => self.install_downloaded_update(),
            UpdateMsg::OpenReleasePage => {
                let url = self
                    .updater
                    .info
                    .as_ref()
                    .map(|r| r.html_url.as_str())
                    .unwrap_or("https://github.com/TheLunatic1/Glyph/releases/latest");
                titlebar::open_url_in_browser(url);
                Task::none()
            }
            UpdateMsg::CheckNow => self.trigger_manual_update_check(),
            UpdateMsg::Noop => Task::none(),
        }
    }

    pub(super) fn start_update_download(&mut self) -> Task<Message> {
        if matches!(
            self.updater.stage,
            UpdateStage::Downloading | UpdateStage::Installing
        ) {
            return Task::none();
        }
        let Some(rel) = self.updater.info.clone() else {
            return self.trigger_manual_update_check();
        };
        if let Some((_, prev)) = self.update_cancel.take() {
            prev.cancel();
        }
        let id = DOWNLOAD_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let token = tokio_util::sync::CancellationToken::new();
        self.update_cancel = Some((id, token.clone()));
        self.updater.stage = UpdateStage::Downloading;
        self.updater.modal_open = true;
        self.updater.progress = None;
        self.updater.downloaded = None;
        self.updater.error = None;

        let dest_dir = self.with_vault(|v| v.data_dir().join("updates").join(&rel.tag_name));
        tokio::spawn(async move {
            let tx = app_bus_sender();
            let res = download_update_asset(&rel, &dest_dir, token, move |prog| {
                let _ = tx.send(BusEvent::UpdateDownloadProgress(id, prog));
            })
            .await
            .map_err(|e| e.to_string());
            let _ = app_bus_sender().send(BusEvent::UpdateDownloadFinished(id, res));
        });
        Task::none()
    }

    pub(super) fn on_update_download_finished(
        &mut self,
        id: u64,
        res: Result<DownloadedUpdate, String>,
    ) -> Task<Message> {
        // A cancelled or replaced download: its end changes nothing, and the
        // running download keeps its cancel token.
        if !is_current_download(self.update_cancel.as_ref().map(|(c, _)| *c), id) {
            return Task::none();
        }
        self.update_cancel = None;
        match res {
            Ok(dl) => {
                self.logger.push(
                    LogLevel::Success,
                    "Updater",
                    format!("Downloaded update installer: {}", dl.asset_name),
                );
                self.updater.downloaded = Some(dl);
                self.updater.stage = UpdateStage::Downloaded;
                self.updater.modal_open = true;
                self.updater.error = None;
            }
            Err(e) => {
                // Cancelling moves the stage away from Downloading first, so
                // the stage says who ended it; the error text is not parsed.
                let cancelled = self.updater.stage != UpdateStage::Downloading;
                if cancelled {
                    self.logger
                        .push(LogLevel::Warning, "Updater", "Update download cancelled");
                    self.updater.progress = None;
                    self.updater.stage = if self.updater.info.is_some() {
                        UpdateStage::Available
                    } else {
                        UpdateStage::Idle
                    };
                } else {
                    self.logger.push(
                        LogLevel::Error,
                        "Updater",
                        format!("Update download failed: {e}"),
                    );
                    self.updater.stage = UpdateStage::Error;
                    self.updater.error = Some(e);
                    self.updater.modal_open = true;
                }
            }
        }
        Task::none()
    }

    pub(super) fn install_downloaded_update(&mut self) -> Task<Message> {
        let Some(dl) = self.updater.downloaded.clone() else {
            return Task::none();
        };
        // Installing quits the app. Unsaved remote files are dealt with first,
        // before the installer is started.
        if dl.install_kind != UpdateInstallKind::MacOsDmgOpen {
            if let Some((&wid, _)) = self
                .server_windows
                .iter()
                .find(|(_, s)| s.editor_guard() != EditorGuard::Proceed)
            {
                self.updater.modal_open = false;
                self.updater.error = Some(
                    "A remote file has unsaved changes. Save or discard it, then install the update."
                        .to_string(),
                );
                if let Some(srv) = self.server_windows.get_mut(&wid) {
                    srv.active_tab = ServerTab::Sftp;
                    srv.sftp.status =
                        Some("Save or close this file before installing the update.".to_string());
                }
                return self.reveal_server_window(wid);
            }
        }
        match launch_update_installer(&dl) {
            Ok(()) => {
                if dl.install_kind == UpdateInstallKind::MacOsDmgOpen {
                    self.updater.modal_open = false;
                    self.updater.stage = UpdateStage::Available;
                    Task::none()
                } else {
                    self.updater.stage = UpdateStage::Installing;
                    self.quit_all()
                }
            }
            Err(e) => {
                self.updater.stage = UpdateStage::Error;
                self.updater.error = Some(e.to_string());
                self.updater.modal_open = true;
                Task::none()
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::is_current_download;

    #[test]
    fn only_the_running_download_may_report() {
        // Running download 2.
        assert!(is_current_download(Some(2), 2));
        // Download 1 was cancelled and 2 started: 1's late end is ignored.
        assert!(!is_current_download(Some(2), 1));
        // Cancelled with nothing running: any late report is ignored.
        assert!(!is_current_download(None, 1));
    }
}
