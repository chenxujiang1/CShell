//! SSH workbench hierarchy; all actions reuse existing connection commands.
use super::*;

pub(super) fn profile(model: &WorkbenchViewModel, tab: TabId) -> Option<&SavedSshProfileViewModel> {
    let id = model
        .workspace_document
        .as_ref()?
        .bindings
        .iter()
        .find(|binding| binding.tab_id == tab)?
        .profile_id?;
    model
        .saved_ssh_profiles
        .iter()
        .find(|p| p.id == id && p.kind == ProfileKind::Ssh)
}

pub(super) fn tooltip(
    model: &WorkbenchViewModel,
    tab: TabId,
    title: &str,
    started: bool,
) -> String {
    let mut text = title.to_owned();
    if let Some(route) = model.ssh_routes.get(&tab) {
        text.push_str(&format!(
            "\nCShell 会话：{route}\n在 Shell 内手动 ssh 不会切换 CShell 的文件与资源目标。"
        ));
    } else if let Some(profile) = profile(model, tab) {
        text.push_str(&format!("\n配置目标：{}", profile.target));
    }
    if let Some(env) = profile(model, tab).and_then(|p| model.profile_environments.get(&p.id)) {
        text.push_str(&format!("\n环境：{}", env.label()));
    }
    if let Some(state) = model.ssh_tab_states.get(&tab) {
        text.push_str(&format!("\nSSH {}", state.label()));
    } else if !started {
        text.push_str("\n尚未连接");
    }
    if let Some(realtime) = model.input_target_tabs.get(&tab) {
        text.push_str(if *realtime {
            "\n接收实时键盘同步"
        } else {
            "\n命令栏接收目标"
        });
    }
    if model.unread_output_tabs.contains(&tab) {
        text.push_str("\n有未查看的新输出");
    }
    text.push_str("\n右键：复制、分屏、移动");
    text
}

pub(super) fn local_shell_selection_supported(model: &WorkbenchViewModel) -> bool {
    model.discovered_local_shell_supported != Some(false)
}

pub(super) fn preferred_local_shell_label(model: &WorkbenchViewModel) -> &str {
    if !local_shell_selection_supported(model) {
        return "默认本地终端";
    }
    model
        .preferred_local_shell
        .as_deref()
        .and_then(|program| {
            model
                .local_shells
                .iter()
                .find(|shell| shell.program == program)
                .map(|shell| shell.name.as_str())
        })
        .or_else(|| model.local_shells.first().map(|shell| shell.name.as_str()))
        .unwrap_or("默认本地终端")
}

pub(super) fn local_shell_menu_body(
    ui: &mut egui::Ui,
    model: &mut WorkbenchViewModel,
    group_id: Option<TabGroupId>,
) {
    crate::form::menu_body(ui, |ui| {
        let direct_supported = local_shell_selection_supported(model);
        if model.local_shells.is_empty() || !direct_supported {
            action(
                ui,
                model,
                "默认本地终端",
                group_id.map_or(
                    WorkbenchMenuCommand::NewWorkspaceTab,
                    WorkbenchMenuCommand::NewWorkspaceTabInGroup,
                ),
            );
        }
        if !model.local_shells.is_empty() {
            if !direct_supported {
                ui.separator();
                ui.label(
                    RichText::new("选择要打开的本地终端（需重启后台启用直开）")
                        .size(11.0)
                        .color(MUTED),
                );
            } else {
                ui.label(
                    RichText::new("选择要打开的本地终端")
                        .size(11.0)
                        .color(MUTED),
                );
            }
            let shells = model.local_shells.clone();
            let preferred = direct_supported.then(|| {
                model
                    .preferred_local_shell
                    .as_deref()
                    .or_else(|| shells.first().map(|shell| shell.program.as_str()))
            });
            for (index, shell) in shells.iter().enumerate() {
                let selected = preferred.flatten() == Some(shell.program.as_str());
                let label = if selected {
                    format!("✓ {}（默认）", shell.name)
                } else {
                    shell.name.clone()
                };
                if ui
                    .add_enabled(direct_supported, egui::Button::new(label))
                    .on_hover_text(format!(
                        "{}\n点击直接打开，并记住为双击空白处与「新终端」的默认终端",
                        shell.program
                    ))
                    .on_disabled_hover_text(
                        "当前后台服务版本不支持直接选择终端类型，请重启后台服务，或先新建并保存本地配置。",
                    )
                    .clicked()
                {
                    model.menu_command = Some(group_id.map_or(
                        WorkbenchMenuCommand::OpenLocalShellIndex(index),
                        |group| WorkbenchMenuCommand::OpenLocalShellInGroup(index, group),
                    ));
                    ui.close();
                }
            }
        }
        let saved_local: Vec<_> = model
            .saved_ssh_profiles
            .iter()
            .filter(|profile| profile.kind == ProfileKind::Local)
            .cloned()
            .collect();
        if !saved_local.is_empty() {
            ui.separator();
            ui.label(RichText::new("已保存本地配置").size(11.0).color(MUTED));
            for profile in saved_local {
                if ui
                    .button(&profile.name)
                    .on_hover_text(format!("{}\n使用已保存配置打开", profile.target))
                    .clicked()
                {
                    model.menu_command = Some(group_id.map_or(
                        WorkbenchMenuCommand::OpenSavedProfile(profile.id),
                        |group| WorkbenchMenuCommand::OpenSavedProfileInGroup(profile.id, group),
                    ));
                    ui.close();
                }
            }
        }
        ui.separator();
        action(
            ui,
            model,
            "新建本地终端配置…",
            WorkbenchMenuCommand::NewLocalProfile,
        );
        action(
            ui,
            model,
            "刷新终端列表",
            WorkbenchMenuCommand::RefreshLocalShells,
        );
    });
}

#[allow(clippy::too_many_arguments)]
pub(super) fn draw_local_shell_split_button(
    ui: &mut egui::Ui,
    model: &mut WorkbenchViewModel,
    enabled: bool,
    visible_label: Option<&str>,
    accessible_label: &str,
    left_width: f32,
    picker_width: f32,
    group_id: Option<TabGroupId>,
    new_command: WorkbenchMenuCommand,
) {
    let preferred_label = preferred_local_shell_label(model).to_owned();
    let left_corners = egui::CornerRadius {
        nw: 4,
        sw: 4,
        ne: 0,
        se: 0,
    };
    let right_corners = egui::CornerRadius {
        nw: 0,
        sw: 0,
        ne: 4,
        se: 4,
    };
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 0.0;
        let left_response = ui
            .scope(|ui| {
                ui.spacing_mut().button_padding = egui::vec2(0.0, 0.0);
                ui.visuals_mut().widgets.inactive.weak_bg_fill = theme::RAISED;
                ui.visuals_mut().widgets.inactive.bg_stroke = Stroke::new(1.0, LINE);
                ui.visuals_mut().widgets.inactive.corner_radius = left_corners;
                ui.visuals_mut().widgets.hovered.corner_radius = left_corners;
                ui.visuals_mut().widgets.active.corner_radius = left_corners;
                let response = ui.add_enabled(
                    enabled,
                    egui::Button::new("")
                        .stroke(Stroke::new(1.0, LINE))
                        .corner_radius(left_corners)
                        .min_size(egui::vec2(left_width, 28.0)),
                );
                let rect = response.rect;
                let fg = if enabled { INK } else { MUTED };
                if let Some(label) = visible_label {
                    let icon_center = egui::pos2(rect.min.x + 14.0, rect.center().y);
                    paint_icon(ui.painter(), icon_center, Icon::Terminal, fg);
                    let galley = ui.painter().layout_no_wrap(
                        label.to_owned(),
                        FontId::proportional(12.5),
                        fg,
                    );
                    let text_pos = egui::pos2(
                        rect.min.x + 27.0,
                        rect.center().y - galley.size().y * 0.5,
                    );
                    ui.painter().galley(text_pos, galley, fg);
                } else {
                    paint_icon(ui.painter(), rect.center(), Icon::TerminalAdd, fg);
                }
                response.widget_info(|| {
                    egui::WidgetInfo::labeled(
                        egui::WidgetType::Button,
                        enabled,
                        accessible_label,
                    )
                });
                response
                    .on_hover_cursor(if enabled {
                        egui::CursorIcon::PointingHand
                    } else {
                        egui::CursorIcon::Default
                    })
                    .on_hover_text(format!(
                        "一键打开本地终端（{preferred_label}）\n点击右侧下拉箭头可切换 PowerShell / CMD / WSL / Git Bash 等终端类型"
                    ))
            })
            .inner;
        if left_response.clicked() {
            model.menu_command = Some(new_command);
        }

        ui.add_enabled_ui(enabled, |ui| {
            ui.spacing_mut().button_padding = egui::vec2(0.0, 0.0);
            ui.visuals_mut().widgets.inactive.weak_bg_fill = theme::RAISED;
            ui.visuals_mut().widgets.inactive.bg_stroke = Stroke::new(1.0, LINE);
            ui.visuals_mut().widgets.inactive.corner_radius = right_corners;
            ui.visuals_mut().widgets.hovered.corner_radius = right_corners;
            ui.visuals_mut().widgets.active.corner_radius = right_corners;
            let (picker_response, _) = egui::containers::menu::MenuButton::from_button(
                egui::Button::new("")
                    .stroke(Stroke::new(1.0, LINE))
                    .corner_radius(right_corners)
                    .min_size(egui::vec2(picker_width, 28.0)),
            )
            .ui(ui, |ui| {
                local_shell_menu_body(ui, model, group_id);
            });
            let fg = if enabled { INK } else { MUTED };
            paint_icon(
                ui.painter(),
                picker_response.rect.center(),
                Icon::ChevronDown,
                fg,
            );
            picker_response.widget_info(|| {
                egui::WidgetInfo::labeled(
                    egui::WidgetType::Button,
                    enabled,
                    "选择终端类型",
                )
            });
            picker_response
                .on_hover_cursor(if enabled {
                    egui::CursorIcon::PointingHand
                } else {
                    egui::CursorIcon::Default
                })
                .on_hover_text(
                    "选择本地终端类型（PowerShell / CMD / WSL / Git Bash）或新建本地配置",
                );
        });
    });
}

pub(super) fn toolbar(ui: &mut egui::Ui, model: &mut WorkbenchViewModel) {
    let available_width = ui.available_width();
    let wide = available_width >= 1080.0;
    let show_local_split = available_width >= 820.0;
    let current_ssh = !model.ssh_control_busy
        && !model.layout_paused
        && model
            .selected_tab
            .and_then(|tab| model.tabs.iter().find(|t| t.id == tab))
            .and_then(|t| t.session_id)
            .is_some_and(|id| model.reusable_ssh_sessions.contains(&id));
    ui.spacing_mut().item_spacing.x = 4.0;
    ui.horizontal_centered(|ui| {
        if tool_button(ui, Icon::Add, "＋ 新建", true, false)
            .on_hover_text("新建并保存 SSH 会话").clicked() {
            model.menu_command = Some(WorkbenchMenuCommand::NewSshProfile);
        }
        if show_local_split {
            draw_local_shell_split_button(
                ui,
                model,
                !model.layout_paused && !model.ssh_control_busy,
                Some("本地终端"),
                "本地终端",
                88.0,
                28.0,
                None,
                WorkbenchMenuCommand::NewWorkspaceTab,
            );
        } else {
            ui.add_enabled_ui(!model.layout_paused && !model.ssh_control_busy, |ui| {
                ui.menu_button("本地", |ui| {
                    local_shell_menu_body(ui, model, None);
                })
                .response
                .on_hover_text("选择并打开本地终端");
            });
        }
        if tool_button(ui, Icon::Sessions, "会话管理", true, false).clicked() {
            model.menu_command = Some(WorkbenchMenuCommand::SshConnections);
        }
        ui.separator();
        let target = model.selected_profile.and_then(|id| model.saved_ssh_profiles.iter().find(|p| p.id == id));
        let hint = target.map_or_else(|| "重新连接当前已断开的 SSH 标签".to_owned(),
            |p| format!("在新标签连接左侧选中的配置：{}\n{}", p.name, p.target));
        if tool_button(ui, Icon::Connect, "连接",
            !model.ssh_control_busy && (model.selected_profile.is_some() || model.can_reconnect_ssh),
            model.selected_profile.is_some() || model.can_reconnect_ssh).on_hover_text(hint).clicked() {
            model.menu_command = model.selected_profile.map(WorkbenchMenuCommand::OpenSavedProfile)
                .or(Some(WorkbenchMenuCommand::ReconnectNewShell));
        }
        if tool_button(ui, Icon::Disconnect, "断开", model.can_disconnect_ssh && !model.ssh_control_busy, false)
            .on_hover_text("断开当前标签的 SSH 连接及其传输，保留终端历史记录").clicked() {
            model.menu_command = Some(WorkbenchMenuCommand::DisconnectSsh);
        }
        if tool_button(ui, Icon::Reconnect, "重新连接", model.can_restart_ssh && !model.ssh_control_busy, false)
            .on_hover_text("重新连接当前标签；已连接时先关闭旧连接，不改变左侧选中的配置").clicked() {
            model.menu_command = Some(WorkbenchMenuCommand::ReconnectSsh);
        }
        ui.separator();
        if wide {
            let available = !model.ssh_control_busy && !model.layout_paused && model.selected_tab
                .and_then(|tab| model.tabs.iter().find(|t| t.id == tab)).and_then(|t| t.session_id)
                .is_some_and(|id| model.reusable_ssh_sessions.contains(&id));
            if tool_button(ui, Icon::Terminal, "复制渠道", available, false)
                .on_hover_text("复用当前已认证的 SSH 连接打开独立 Shell；无需再次输入动态码，共享连接断开会影响所有渠道").clicked()
                && let Some(tab) = model.selected_tab {
                model.menu_command = Some(WorkbenchMenuCommand::CloneSshChannel(tab));
            }
        }
        if tool_button(ui, Icon::Folder, "SFTP", model.can_sftp && !model.ssh_control_busy, false)
            .on_hover_text("为当前 SSH 连接打开独立文件管理窗口，复用现有认证").clicked() {
            model.menu_command = Some(WorkbenchMenuCommand::SftpFiles);
        }
        if tool_button(ui, Icon::Server, "资源", current_ssh, false)
            .on_hover_text("服务器资源 · 查看当前 SSH 会话的 CPU、内存和负载；默认只采集一次")
            .on_disabled_hover_text("请先切换到已连接的 SSH 标签；连接操作或工作区暂停时不可用。").clicked() {
            model.menu_command = Some(WorkbenchMenuCommand::ServerResources);
        }
        if wide && tool_button(ui, Icon::Search, "查找", true, false).on_hover_text("查找终端 · Ctrl+Shift+F").clicked() {
            model.menu_command = Some(WorkbenchMenuCommand::SearchTerminal);
        }
        ui.menu_button("分屏", |ui| crate::form::menu_body(ui, |ui| {
            action(ui, model, "向右分屏", WorkbenchMenuCommand::SplitWorkspace(SplitAxis::Horizontal));
            action(ui, model, "向下分屏", WorkbenchMenuCommand::SplitWorkspace(SplitAxis::Vertical));
        }));
        ui.menu_button("更多", |ui| crate::form::menu_body(ui, |ui| {
            if !wide {
                if let Some(tab) = model.selected_tab { duplicate_channel_action(ui, model, tab); }
                action(ui, model, "查找终端", WorkbenchMenuCommand::SearchTerminal);
                ui.separator();
            }
            ui.menu_button("本地终端", |ui| {
                local_shell_menu_body(ui, model, None);
            });
            action(ui, model, "凭据管理…", WorkbenchMenuCommand::Credentials);
            action(ui, model, "全局默认设置…", WorkbenchMenuCommand::GlobalSettings);
            if model.task_view { action(ui, model, "返回终端", WorkbenchMenuCommand::TerminalView); }
            if let Some(tab) = model.selected_tab {
                ui.separator();
                let can_close = !model.ssh_control_busy && !model.layout_paused;
                let tab_group_tabs = tabs_in_tab_group(model, tab);
                let focused_tabs = focused_group_tabs(model);
                if ui.add_enabled(can_close, egui::Button::new("关闭当前标签")).clicked() {
                    model.menu_command = Some(WorkbenchMenuCommand::CloseWorkspaceTab(tab));
                    ui.close();
                }
                if ui
                    .add_enabled(
                        can_close && tab_group_tabs.len() > 1,
                        egui::Button::new("关闭其他标签页"),
                    )
                    .clicked()
                {
                    model.menu_command = Some(WorkbenchMenuCommand::CloseWorkspaceTabs(
                        TabCloseScope::Other(tab),
                    ));
                    ui.close();
                }
                let has_disconnected = focused_tabs.iter().any(|t| is_tab_disconnected(model, *t));
                if ui
                    .add_enabled(
                        can_close && has_disconnected,
                        egui::Button::new("关闭已断开的标签页"),
                    )
                    .clicked()
                {
                    model.menu_command = Some(WorkbenchMenuCommand::CloseWorkspaceTabs(
                        TabCloseScope::Disconnected(None),
                    ));
                    ui.close();
                }
                if ui
                    .add_enabled(
                        can_close && !focused_tabs.is_empty(),
                        egui::Button::new("关闭所有标签页"),
                    )
                    .clicked()
                {
                    model.menu_command = Some(WorkbenchMenuCommand::CloseWorkspaceTabs(
                        TabCloseScope::All(None),
                    ));
                    ui.close();
                }
            }
        }));
    });
}

pub(super) fn identity(
    ui: &mut egui::Ui,
    model: &WorkbenchViewModel,
    rect: egui::Rect,
    tab: TabId,
    id: egui::Id,
) -> egui::Rect {
    if !is_ssh_tab(model, tab) && profile(model, tab).is_none() {
        return rect;
    }
    let bar = egui::Rect::from_min_max(
        rect.min,
        egui::pos2(rect.max.x, (rect.min.y + 28.0).min(rect.max.y)),
    );
    let focused = model.selected_tab == Some(tab);
    let state = model.ssh_tab_states.get(&tab).copied();
    let color = state.map_or(MUTED, ssh_state_color);
    ui.painter()
        .rect_filled(bar, 0.0, if focused { theme::SELECTED } else { PANEL });
    ui.painter().line_segment(
        [bar.left_bottom(), bar.right_bottom()],
        Stroke::new(1.0, LINE),
    );
    if focused {
        ui.painter().rect_filled(
            egui::Rect::from_min_max(
                bar.min,
                egui::pos2((bar.min.x + 3.0).min(bar.max.x), bar.max.y),
            ),
            0.0,
            ACCENT,
        );
    }
    let name = profile(model, tab)
        .map(|p| p.name.as_str())
        .or_else(|| {
            model
                .tabs
                .iter()
                .find(|t| t.id == tab)
                .map(|t| t.title.as_str())
        })
        .unwrap_or("SSH");
    let target = model
        .ssh_routes
        .get(&tab)
        .map(|route| format!("SSH：{route}"))
        .or_else(|| profile(model, tab).map(|p| format!("配置：{}", p.target)))
        .unwrap_or_else(|| "SSH 会话".into());
    let mut row = ui.new_child(
        egui::UiBuilder::new()
            .id_salt((id, "ssh-identity"))
            .max_rect(bar.shrink2(egui::vec2(8.0, 2.0)))
            .layout(Layout::left_to_right(Align::Center)),
    );
    row.set_clip_rect(bar);
    row.spacing_mut().item_spacing.x = 6.0;
    row.horizontal(|ui| {
        if let Some(env) = profile(model, tab).and_then(|p| model.profile_environments.get(&p.id)) {
            ui.add_sized(
                [42.0f32.min((bar.width() * 0.22).max(1.0)), 22.0],
                egui::Label::new(
                    RichText::new(env.label())
                        .size(12.0)
                        .strong()
                        .color(env.color()),
                )
                .truncate(),
            )
            .on_hover_text(format!("环境标记：{}", env.label()));
        }
        let state_width = (ui.available_width() * 0.32).min(76.0);
        ui.add_sized(
            [state_width, 22.0],
            egui::Label::new(
                RichText::new(state.map_or("待连接", SshConnectionState::label))
                    .size(12.0)
                    .color(color),
            )
            .halign(Align::Min)
            .truncate(),
        );
        if focused && bar.width() >= 430.0 {
            ui.small(if state == Some(SshConnectionState::Connected) {
                "当前输入"
            } else {
                "当前面板"
            });
        }
        let name_width = (ui
            .painter()
            .layout_no_wrap(name.to_owned(), FontId::proportional(12.0), INK)
            .size()
            .x
            + 12.0)
            .min(ui.available_width() * 0.34)
            .min(160.0);
        ui.add_sized(
            [name_width, 22.0],
            egui::Label::new(RichText::new(name).size(12.0).strong())
                .halign(Align::Min)
                .truncate(),
        )
        .on_hover_text(name);
        ui.add_sized(
            [ui.available_width().max(0.0), 22.0],
            egui::Label::new(RichText::new(&target).monospace().size(12.0).color(MUTED))
                .halign(Align::Min)
                .truncate(),
        )
        .on_hover_text(tooltip(model, tab, name, state.is_some()));
    });
    egui::Rect::from_min_max(egui::pos2(rect.min.x, bar.max.y), rect.max)
}
