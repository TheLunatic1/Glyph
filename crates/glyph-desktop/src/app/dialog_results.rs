//! Answers of file pickers and background jobs started from the host dialogs
//! (identities, host import / export) and from the Settings dialog.

use super::*;

impl GlyphApp {
    pub(super) fn on_identity_key_file_picked(&mut self, opt: Option<String>) -> Task<Message> {
        if let (Some(path), Some(crate::ui::host_modals::HostModal::Identities(st))) =
            (opt, &mut self.host_modal)
        {
            st.private_key_path = path;
        }
        Task::none()
    }

    pub(super) fn on_import_hosts_ssh_file_picked(&mut self, opt: Option<String>) -> Task<Message> {
        if let (Some(path), Some(crate::ui::host_modals::HostModal::ImportHosts(st))) =
            (opt, &mut self.host_modal)
        {
            st.ssh_config_path = path;
        }
        Task::none()
    }

    pub(super) fn on_export_ssh_config_done(
        &mut self,
        res: Result<Option<String>, String>,
    ) -> Task<Message> {
        if let Some(crate::ui::host_modals::HostModal::ImportHosts(st)) = &mut self.host_modal {
            match res {
                Ok(Some(p)) => {
                    st.error = None;
                    st.status = Some(format!("Exported OpenSSH config -> {p}"));
                }
                Ok(None) => {}
                Err(e) => st.error = Some(e),
            }
        }
        Task::none()
    }

    pub(super) fn on_import_putty_file_loaded(
        &mut self,
        res: Result<Option<(String, String)>, String>,
    ) -> Task<Message> {
        if let Some(crate::ui::host_modals::HostModal::ImportHosts(st)) = &mut self.host_modal {
            match res {
                Ok(Some((path, body))) => {
                    st.putty_csv_path = path;
                    st.putty_text = body.clone();
                    let parsed = glyph_core::importers::parse_putty_or_csv(&body);
                    st.selected = vec![true; parsed.len()];
                    st.status = Some(format!("Loaded {} host(s) from file.", parsed.len()));
                    st.error = None;
                    st.preview = parsed;
                }
                Ok(None) => {}
                Err(e) => st.error = Some(e),
            }
        }
        Task::none()
    }

    pub(super) fn on_cloud_hosts_fetched(
        &mut self,
        res: Result<Vec<glyph_core::models::ServerConfigInput>, String>,
    ) -> Task<Message> {
        if let Some(crate::ui::host_modals::HostModal::ImportHosts(st)) = &mut self.host_modal {
            st.loading = false;
            match res {
                Ok(list) => {
                    st.selected = vec![true; list.len()];
                    st.status = Some(format!("Fetched {} cloud instance(s).", list.len()));
                    st.error = None;
                    st.preview = list;
                }
                Err(e) => st.error = Some(e),
            }
        }
        Task::none()
    }

    pub(super) fn on_sync_folder_picked(&mut self, opt: Option<String>) -> Task<Message> {
        if let (Some(path), Some(ManagerModal::Settings(st))) = (opt, &mut self.modal) {
            st.sync_folder_path = path;
        }
        Task::none()
    }

    pub(super) fn on_sync_finished(&mut self, res: Result<String, String>) -> Task<Message> {
        if let Some(ManagerModal::Settings(st)) = &mut self.modal {
            st.sync_busy = false;
            match res {
                Ok(msg) => {
                    st.sync_error = None;
                    st.sync_status = Some(msg);
                }
                Err(e) => st.sync_error = Some(e),
            }
        }
        self.refresh_vault_cache();
        Task::none()
    }

    pub(super) fn on_form_private_key_picked(&mut self, path_opt: Option<String>) -> Task<Message> {
        if let (Some(form), Some(path)) = (&mut self.form, path_opt) {
            form.private_key_path = path;
        }
        Task::none()
    }

    pub(super) fn on_custom_mcp_path_picked(&mut self, path_opt: Option<String>) -> Task<Message> {
        if let (Some(ManagerModal::Settings(st)), Some(p)) = (&mut self.modal, path_opt) {
            st.custom_path = p;
        }
        Task::none()
    }
}
