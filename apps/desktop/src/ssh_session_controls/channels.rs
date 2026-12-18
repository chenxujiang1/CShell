use super::*;
impl DesktopApp {
    pub(crate) fn clone_terminal_tab(&mut self, source: TabId, reuse: bool) {
        if !self.workspace_loaded
            || !self.workspace.writable
            || self.workspace.pending_launch.is_some()
            || self.closing_workspace_tab.is_some()
            || !self.pending_close_tabs.is_empty()
        {
            return;
        }
        let source_session = self.workspace.sessions.get(&source).copied();
        if reuse
            && !source_session.is_some_and(|id| self.view_model.reusable_ssh_sessions.contains(&id))
        {
            self.view_model.input_warning = Some("原 SSH 渠道不可用，请先连接 SSH".into());
            return;
        }
        let Some(tab) = self.workspace.clone_session_tab(source) else {
            return;
        };
        let (profile, local_program) = self
            .workspace
            .document
            .bindings
            .iter()
            .find(|b| b.tab_id == tab)
            .map_or((None, None), |b| (b.profile_id, b.local_program.clone()));
        self.switch_tab_view(tab);
        self.view_model.selected = None;
        self.pending_tab = None;
        self.pending_preferred_local_shell = None;
        self.workspace.pending_launch = Some(tab);
        let direct_local_supported =
            self.view_model.discovered_local_shell_supported != Some(false);
        let cloned_local_target = if !reuse {
            if let Some(profile_id) = profile {
                self.saved_local_target_for_profile(profile_id)
            } else {
                local_program
                    .clone()
                    .filter(|_| direct_local_supported)
                    .or_else(|| self.default_local_shell_program())
                    .map(|program| SessionLocalTarget {
                        program,
                        wsl_distro: None,
                    })
            }
        } else {
            None
        };
        self.pending_launch_local_program = cloned_local_target.map(|target| (tab, target));
        let accepted = self.daemon.as_ref().is_some_and(|daemon| {
            if reuse {
                source_session.is_some_and(|source| daemon.duplicate_ssh_channel(source, profile))
            } else if let Some(id) = profile {
                daemon.open_profile(id)
            } else if let Some(program) = local_program.filter(|_| direct_local_supported) {
                daemon.new_local_shell(program)
            } else {
                daemon.new_default_shell()
            }
        });
        if !accepted {
            self.workspace.pending_launch = None;
            self.pending_launch_local_program = None;
            self.view_model.workspace_status = "创建请求未提交，请稍后重试".into();
        }
        self.refresh_workspace_tabs();
    }
}
