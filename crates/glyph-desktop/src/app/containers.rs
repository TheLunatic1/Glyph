//! The Docker / Podman page of a server window.

use super::*;

impl GlyphApp {
    pub(super) fn handle_containers_msg(
        &mut self,
        wid: window::Id,
        msg: ContainersPageMsg,
    ) -> Task<Message> {
        let Some(srv) = self.server_windows.get_mut(&wid) else {
            return Task::none();
        };
        let sess = srv.session.clone();

        match msg {
            ContainersPageMsg::SelectListTab => srv.containers.active_tab = None,
            ContainersPageMsg::SwitchContainerTab(cid) => {
                srv.containers.active_tab = Some(cid.clone());
                if let Some(det) = srv.containers.details.get(&cid) {
                    let running = det.summary.state.eq_ignore_ascii_case("running");
                    if srv.containers.begin_detail_load(&cid) {
                        spawn_load_container_detail(wid, sess, cid, running);
                    }
                }
            }
            ContainersPageMsg::CloseContainerTab(cid) => {
                srv.containers.open_tabs.retain(|t| t != &cid);
                srv.containers.details.remove(&cid);
                if srv.containers.active_tab.as_deref() == Some(cid.as_str()) {
                    srv.containers.active_tab = srv.containers.open_tabs.last().cloned();
                }
            }
            ContainersPageMsg::OpenContainerTab(summary) => {
                let cid = summary.id.clone();
                let running = summary.state.eq_ignore_ascii_case("running");
                if !srv.containers.open_tabs.contains(&cid) {
                    srv.containers.open_tabs.push(cid.clone());
                }
                srv.containers
                    .details
                    .entry(cid.clone())
                    .or_insert_with(|| ContainerTabDetail::new(summary));
                srv.containers.active_tab = Some(cid.clone());
                srv.last_container_poll = Instant::now();
                if srv.containers.begin_detail_load(&cid) {
                    spawn_load_container_detail(wid, sess, cid, running);
                }
            }
            ContainersPageMsg::Refresh => {
                srv.containers.loading = true;
                spawn_list_containers(wid, sess);
            }
            ContainersPageMsg::SearchChanged(q) => srv.containers.search = q,
            ContainersPageMsg::ToggleCompose => {
                srv.containers.show_compose = !srv.containers.show_compose;
            }
            ContainersPageMsg::ComposePathChanged(p) => {
                srv.containers.compose_path = p;
                // The question was about the old path.
                srv.containers.confirm_compose_down = false;
            }
            ContainersPageMsg::ComposeUp => {
                if srv.containers.compose_busy {
                    return Task::none();
                }
                let dir = srv.containers.compose_path.clone();
                srv.containers.compose_busy = true;
                tokio::spawn(async move {
                    let res = sess
                        .compose_action(&dir, true)
                        .await
                        .map_err(|e| e.to_string());
                    let _ = app_bus_sender().send(BusEvent::ComposeDone(wid, res));
                });
            }
            ContainersPageMsg::AskComposeDown => {
                if srv.containers.compose_path.trim().is_empty() {
                    srv.containers.error =
                        Some("Enter the folder of the Compose project first.".to_string());
                } else {
                    srv.containers.confirm_compose_down = true;
                }
            }
            ContainersPageMsg::CancelComposeDown => srv.containers.confirm_compose_down = false,
            ContainersPageMsg::ComposeDown => {
                // Stops and removes the project's containers: only after the
                // question was answered.
                if !std::mem::take(&mut srv.containers.confirm_compose_down)
                    || srv.containers.compose_busy
                {
                    return Task::none();
                }
                let dir = srv.containers.compose_path.clone();
                srv.containers.compose_busy = true;
                tokio::spawn(async move {
                    let res = sess
                        .compose_action(&dir, false)
                        .await
                        .map_err(|e| e.to_string());
                    let _ = app_bus_sender().send(BusEvent::ComposeDone(wid, res));
                });
            }
            ContainersPageMsg::Action(cid, action) => {
                tokio::spawn(async move {
                    let res = sess
                        .container_action(&cid, action)
                        .await
                        .map_err(|e| e.to_string());
                    let _ = app_bus_sender().send(BusEvent::ContainerActionDone(wid, res));
                });
            }
            ContainersPageMsg::SelectSubTab(cid, subtab) => {
                if let Some(det) = srv.containers.details.get_mut(&cid) {
                    det.subtab = subtab;
                    let running = det.summary.state.eq_ignore_ascii_case("running");
                    if srv.containers.begin_detail_load(&cid) {
                        spawn_load_container_detail(wid, sess, cid, running);
                    }
                }
            }
            ContainersPageMsg::RefreshDetail(cid) => {
                if let Some(det) = srv.containers.details.get(&cid) {
                    let running = det.summary.state.eq_ignore_ascii_case("running");
                    if srv.containers.begin_detail_load(&cid) {
                        spawn_load_container_detail(wid, sess, cid, running);
                    }
                }
            }
            ContainersPageMsg::RestartPolicyChanged(cid, val) => {
                if let Some(det) = srv.containers.details.get_mut(&cid) {
                    det.restart_policy = val;
                }
            }
            ContainersPageMsg::MemLimitChanged(cid, val) => {
                if let Some(det) = srv.containers.details.get_mut(&cid) {
                    det.mem_limit = val;
                }
            }
            ContainersPageMsg::CpuLimitChanged(cid, val) => {
                if let Some(det) = srv.containers.details.get_mut(&cid) {
                    det.cpu_limit = val;
                }
            }
            ContainersPageMsg::ApplyUpdate(cid) => {
                if let Some(det) = srv.containers.details.get(&cid) {
                    let r = Some(det.restart_policy.clone()).filter(|s| !s.trim().is_empty());
                    let m = Some(det.mem_limit.clone()).filter(|s| !s.trim().is_empty());
                    let c = Some(det.cpu_limit.clone()).filter(|s| !s.trim().is_empty());
                    let cid_c = cid.clone();
                    tokio::spawn(async move {
                        let res = sess
                            .container_update(&cid_c, r.as_deref(), m.as_deref(), c.as_deref())
                            .await
                            .map_err(|e| e.to_string());
                        let _ =
                            app_bus_sender().send(BusEvent::ContainerUpdateDone(wid, cid_c, res));
                    });
                }
            }
        }
        Task::none()
    }

    pub(super) fn on_container_detail_loaded(
        &mut self,
        window_id: window::Id,
        id: String,
        logs: Result<String, String>,
        inspect: Result<ContainerDetails, String>,
    ) {
        if let Some(srv) = self.server_windows.get_mut(&window_id) {
            srv.containers.finish_detail_load(&id);
            if let Some(det) = srv.containers.details.get_mut(&id) {
                det.loading = false;
                match logs {
                    Ok(txt) => det.logs = txt,
                    Err(e) => det.logs = format!("Failed to fetch logs: {e}"),
                }
                match inspect {
                    Ok(ins) => {
                        if (det.restart_policy.is_empty() || det.restart_policy == "unless-stopped")
                            && !ins.restart_policy.is_empty()
                            && ins.restart_policy != "—"
                        {
                            det.restart_policy = ins.restart_policy.clone();
                        }
                        det.inspect = Some(ins);
                    }
                    Err(e) => srv.containers.error = Some(e),
                }
            }
        }
    }
}

pub(super) fn spawn_list_containers(wid: window::Id, sess: SshSession) {
    tokio::spawn(async move {
        let res = sess
            .list_containers()
            .await
            .map(|(_, list)| list)
            .map_err(|e| e.to_string());
        let _ = app_bus_sender().send(BusEvent::ContainersListed(wid, res));
    });
}

pub(super) fn spawn_load_container_detail(
    wid: window::Id,
    sess: SshSession,
    id: String,
    is_running: bool,
) {
    tokio::spawn(async move {
        let (logs_res, inspect_res) = tokio::join!(
            sess.container_logs(&id, 250),
            sess.container_inspect(&id, is_running)
        );
        let _ = app_bus_sender().send(BusEvent::ContainerDetailLoaded {
            window_id: wid,
            id,
            logs: logs_res.map_err(|e| e.to_string()),
            inspect: inspect_res.map_err(|e| e.to_string()),
        });
    });
}
