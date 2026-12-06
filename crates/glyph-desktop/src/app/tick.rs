//! The periodic tick: splash fade, idle lock, the connecting dialog's timer,
//! flushing session recordings, container detail polling and tray menu commands.

use super::*;

impl GlyphApp {
    pub(super) fn handle_tick(&mut self) -> Task<Message> {
        if !self.tray_initialized {
            self.boot_tick_count = self.boot_tick_count.saturating_add(1);
            if self.boot_tick_count >= 2 {
                self.tray_initialized = true;
                self.tray = TrayManager::init(&self.servers);
                if let Some(tray) = &self.tray {
                    tray.set_locked(self.locked);
                }
            }
        }
        if self.show_splash {
            if self.splash_started_at.is_none() {
                self.boot_tick_count = self.boot_tick_count.saturating_add(1);
                if self.boot_tick_count >= 2 {
                    self.splash_started_at = Some(Instant::now());
                }
            }
            if let Some(started) = self.splash_started_at {
                let elapsed_ms = started.elapsed().as_millis() as u64;
                if elapsed_ms < 1150 {
                    self.splash_alpha = 1.0;
                } else if elapsed_ms < 1500 {
                    let t = (elapsed_ms - 1150) as f32 / 350.0;
                    self.splash_alpha = (1.0 - t).clamp(0.0, 1.0);
                } else {
                    self.splash_alpha = 0.0;
                    self.show_splash = false;
                }
            }
        }

        if !self.locked && self.app_lock_cfg.enabled && self.app_lock_cfg.idle_timeout_mins > 0 {
            let limit_secs = u64::from(self.app_lock_cfg.idle_timeout_mins) * 60;
            if self.last_activity.elapsed().as_secs() >= limit_secs {
                self.locked = true;
                self.lock_screen = crate::ui::lock_screen::LockScreenState {
                    idle_locked: true,
                    ..Default::default()
                };
            }
        }

        if let Some(ManagerModal::Connecting(st)) = &mut self.modal {
            if st.error.is_none() && st.host_key_prompt.is_none() && st.auth_prompt.is_none() {
                if let Some(started) = self.connect_started_at {
                    st.elapsed_ms = started.elapsed().as_millis() as u64;
                }
                st.blink_on = !st.blink_on;
            }
        }

        // Session recordings buffer their output; push what an idle session left in
        // the buffer to disk.
        for srv in self.server_windows.values_mut() {
            for rec in srv.terminal.recorders.values_mut() {
                rec.flush_if_due();
            }
        }
        for qt in self.quick_windows.values_mut() {
            if let Some(rec) = &mut qt.recorder {
                rec.flush_if_due();
            }
        }

        // Poll open container detail logs/stats every 3 seconds
        for (&wid, srv) in &mut self.server_windows {
            // A window that lost its session has nothing to poll.
            if srv.active_tab == ServerTab::Containers
                && srv.disconnected.is_none()
                && srv.last_container_poll.elapsed() >= Duration::from_secs(3)
            {
                if let Some(cid) = srv.containers.active_tab.clone() {
                    if let Some(det) = srv.containers.details.get(&cid) {
                        if matches!(det.subtab, ContainerSubTab::Logs | ContainerSubTab::Inspect) {
                            srv.last_container_poll = Instant::now();
                            let running = det.summary.state.eq_ignore_ascii_case("running");
                            // A slow server must not collect a pile of overlapping
                            // polls: the next one waits for the last to answer.
                            if srv.containers.begin_detail_load(&cid) {
                                spawn_load_container_detail(wid, srv.session.clone(), cid, running);
                            }
                        }
                    }
                }
            }
        }

        let cmds = self
            .tray
            .as_ref()
            .map(TrayManager::drain_commands)
            .unwrap_or_default();

        let mut tasks = Vec::new();
        for cmd in cmds {
            match cmd {
                TrayCommand::ToggleMain => {
                    if let Some(mid) = self.manager_window {
                        if self.manager_visible {
                            self.manager_window = None;
                            self.manager_visible = false;
                            tasks.push(window::close(mid));
                        } else {
                            tasks.push(self.show_manager_window());
                        }
                    } else {
                        tasks.push(self.show_manager_window());
                    }
                }
                TrayCommand::OpenServer(server_id) => {
                    if self.locked {
                        // The tray entry is disabled while locked; a click that was
                        // already queued only brings the lock screen forward.
                        tasks.push(self.show_manager_window());
                    } else {
                        tasks.push(self.start_connect(server_id));
                    }
                }
                TrayCommand::Exit => {
                    return self.request_quit();
                }
            }
        }

        if tasks.is_empty() {
            Task::none()
        } else {
            Task::batch(tasks)
        }
    }
}
