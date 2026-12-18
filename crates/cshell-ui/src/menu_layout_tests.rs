// Test fixtures deliberately panic on failed setup and mutate defaults for individual cases.
use super::*;
use crate::tests::{button_center, classic_context};

fn frame(
    context: &egui::Context,
    model: &mut WorkbenchViewModel,
    size: egui::Vec2,
    events: Vec<egui::Event>,
) -> egui::accesskit::TreeUpdate {
    let mut output = context.run_ui(
        egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, size)),
            events,
            ..Default::default()
        },
        |ui| {
            let _ = draw_workbench(ui, model);
        },
    );
    output.textures_delta.clear();
    output
        .platform_output
        .accesskit_update
        .expect("accessible menus")
}

fn click(
    context: &egui::Context,
    model: &mut WorkbenchViewModel,
    size: egui::Vec2,
    pos: egui::Pos2,
) {
    frame(
        context,
        model,
        size,
        vec![
            egui::Event::PointerMoved(pos),
            egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            },
            egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            },
        ],
    );
}

#[test]
fn top_menus_and_nested_actions_fit_and_dispatch() {
    for size in [egui::vec2(900.0, 600.0), egui::vec2(720.0, 480.0)] {
        for path in [
            vec!["文件"],
            vec!["编辑"],
            vec!["查看"],
            vec!["会话"],
            vec!["帮助"],
            vec!["分屏"],
            vec!["工具", "高级设置"],
            vec!["工具", "批量文件与混合任务"],
        ] {
            let context = classic_context();
            context.enable_accesskit();
            let mut model = WorkbenchViewModel::default();
            frame(&context, &mut model, size, vec![]);
            let mut tree = frame(&context, &mut model, size, vec![]);
            for label in &path {
                let node = tree
                    .nodes
                    .iter()
                    .find(|(_, n)| {
                        n.label()
                            .is_some_and(|s| s.trim_end_matches('⏵').trim_end() == *label)
                    })
                    .unwrap_or_else(|| panic!("missing {label}"));
                let b = node.1.bounds().expect("menu button bounds");
                let pos = egui::pos2(((b.x0 + b.x1) / 2.0) as f32, ((b.y0 + b.y1) / 2.0) as f32);
                click(&context, &mut model, size, pos);
                for _ in 0..2 {
                    tree = frame(&context, &mut model, size, vec![]);
                }
            }
            for (_, node) in &tree.nodes {
                if node.role() != egui::accesskit::Role::Button {
                    continue;
                }
                if let Some(b) = node.bounds() {
                    assert!(
                        b.x0 >= -1.0
                            && b.y0 >= -1.0
                            && b.x1 <= f64::from(size.x) + 1.0
                            && b.y1 <= f64::from(size.y) + 1.0,
                        "{path:?}: {:?} outside {size:?}: {b:?}",
                        node.label()
                    );
                }
            }
            let leaf = match path.last().copied() {
                Some("高级设置") => Some(("SSH 能力…", WorkbenchMenuCommand::SshProviders)),
                Some("批量文件与混合任务") => {
                    Some(("多主机上传", WorkbenchMenuCommand::UploadTask))
                }
                _ => None,
            };
            if let Some((label, expected)) = leaf {
                let pos = button_center(&tree, label);
                click(&context, &mut model, size, pos);
                assert_eq!(model.menu_command, Some(expected));
            }
        }
    }
}

#[test]
fn ssh_toolbar_controls_fit_dispatch_and_block_repeated_operations() {
    for size in [
        egui::vec2(720.0, 480.0),
        egui::vec2(900.0, 600.0),
        egui::vec2(1280.0, 800.0),
    ] {
        let context = classic_context();
        context.enable_accesskit();
        let mut model = WorkbenchViewModel {
            can_disconnect_ssh: true,
            can_restart_ssh: true,
            ..Default::default()
        };
        for _ in 0..2 {
            frame(&context, &mut model, size, vec![]);
        }
        for (label, command) in [
            ("断开", WorkbenchMenuCommand::DisconnectSsh),
            ("重新连接", WorkbenchMenuCommand::ReconnectSsh),
        ] {
            let tree = frame(&context, &mut model, size, vec![]);
            let node = &tree
                .nodes
                .iter()
                .find(|(_, n)| {
                    n.label() == Some(label) && n.role() == egui::accesskit::Role::Button
                })
                .unwrap()
                .1;
            let bounds = node.bounds().unwrap();
            assert!(
                bounds.x0 >= 0.0 && bounds.x1 <= f64::from(size.x),
                "{label} outside {size:?}: {bounds:?}"
            );
            let position = button_center(&tree, label);
            model.menu_command = None;
            click(&context, &mut model, size, position);
            assert_eq!(model.menu_command, Some(command));
            model.menu_command = None;
            model.ssh_control_busy = true;
            let busy = frame(&context, &mut model, size, vec![]);
            let position = button_center(&busy, label);
            click(&context, &mut model, size, position);
            assert_eq!(model.menu_command, None, "busy controls must not dispatch");
            model.ssh_control_busy = false;
        }
        for label in ["断开", "重新连接"] {
            model.can_disconnect_ssh = false;
            model.can_restart_ssh = false;
            model.menu_command = None;
            let tree = frame(&context, &mut model, size, vec![]);
            let position = button_center(&tree, label);
            click(&context, &mut model, size, position);
            assert_eq!(model.menu_command, None);
        }
    }
}

#[test]
fn disconnected_ssh_is_visible_in_tab_banner_and_status_and_reconnect_targets_that_tab() {
    for size in [
        egui::vec2(720.0, 480.0),
        egui::vec2(900.0, 600.0),
        egui::vec2(1280.0, 800.0),
    ] {
        let context = classic_context();
        context.enable_accesskit();
        let tab = cshell_domain::TabId::new();
        let mut model = WorkbenchViewModel {
            selected_tab: Some(tab),
            can_restart_ssh: true,
            tabs: vec![WorkspaceTabViewModel {
                id: tab,
                title: "operator@server.example.test".into(),
                session_id: None,
            }],
            ..Default::default()
        };
        for state in [
            SshConnectionState::Disconnecting,
            SshConnectionState::Reconnecting,
            SshConnectionState::Unconfirmed,
            SshConnectionState::Disconnected,
            SshConnectionState::Connected,
        ] {
            model.ssh_tab_states.insert(tab, state);
            model.ssh_control_busy = matches!(
                state,
                SshConnectionState::Disconnecting | SshConnectionState::Reconnecting
            );
            model.tabs[0].session_id = if state == SshConnectionState::Disconnected {
                None
            } else {
                Some(cshell_domain::SessionId::new())
            };
            for _ in 0..2 {
                frame(&context, &mut model, size, vec![]);
            }
            let tree = frame(&context, &mut model, size, vec![]);
            let visible = tree
                .nodes
                .iter()
                .map(|(_, n)| format!("{} {}", n.label().unwrap_or(""), n.value().unwrap_or("")))
                .collect::<Vec<_>>()
                .join("\n");
            assert!(visible.contains(state.label()), "missing state {state:?}");
            assert_eq!(
                visible.contains("SSH 已断开"),
                state == SshConnectionState::Disconnected
            );
            if state == SshConnectionState::Disconnected {
                assert!(visible.contains("输入文字或按 Enter 重新连接"));
                assert!(visible.contains("本次输入不会发送到新终端"));
                assert!(
                    tree.nodes
                        .iter()
                        .any(|(_, n)| n.role() == egui::accesskit::Role::Label
                            && (n.value() == Some("已断开") || n.label() == Some("已断开"))),
                    "tab must have a visible badge"
                );
                let button = tree
                    .nodes
                    .iter()
                    .filter(|(_, n)| {
                        n.role() == egui::accesskit::Role::Button && n.label() == Some("重新连接")
                    })
                    .max_by(|(_, a), (_, b)| {
                        a.bounds().unwrap().y0.total_cmp(&b.bounds().unwrap().y0)
                    })
                    .unwrap();
                let b = button.1.bounds().unwrap();
                assert!(b.y0 > 100.0, "use the terminal banner button");
                assert!(b.x0 >= 0.0 && b.x1 <= f64::from(size.x) && b.y1 <= f64::from(size.y));
                model.menu_command = None;
                click(
                    &context,
                    &mut model,
                    size,
                    egui::pos2(((b.x0 + b.x1) / 2.0) as f32, ((b.y0 + b.y1) / 2.0) as f32),
                );
                assert_eq!(
                    model.menu_command,
                    Some(WorkbenchMenuCommand::ReconnectSshTab(tab))
                );
            }
        }
    }
}

#[test]
fn toolbar_keeps_core_actions_in_bounds_at_supported_widths_and_scales() {
    for scale in [1.0, 1.25, 1.5, 2.0] {
        for width in [720.0, 900.0, 1280.0] {
            let context = classic_context();
            context.enable_accesskit();
            context.set_pixels_per_point(scale);
            let size = egui::vec2(width, 600.0);
            let mut model = WorkbenchViewModel::default();
            for _ in 0..3 {
                frame(&context, &mut model, size, vec![]);
            }
            let tree = frame(&context, &mut model, size, vec![]);
            let mut previous = 0.0;
            for label in [
                "＋ 新建",
                "会话管理",
                "连接",
                "断开",
                "重新连接",
                "SFTP",
                "资源",
                "分屏",
                "更多",
            ] {
                let node = &tree
                    .nodes
                    .iter()
                    .find(|(_, n)| {
                        n.role() == egui::accesskit::Role::Button && n.label() == Some(label)
                    })
                    .unwrap()
                    .1;
                let b = node.bounds().unwrap();
                assert!(
                    b.x0 >= previous && b.x1 <= f64::from(width) + 1.0,
                    "{label} overlaps or leaves {width} at {scale}: {b:?}"
                );
                previous = b.x1;
            }
        }
    }
}

#[test]
fn resource_toolbar_uses_the_active_authenticated_session_and_respects_busy_state() {
    for width in [720.0, 1280.0] {
        for enabled in [false, true] {
            for busy in [false, true] {
                let context = classic_context();
                context.enable_accesskit();
                let size = egui::vec2(width, 600.0);
                let tab = TabId::new();
                let session = SessionId::new();
                let mut model = WorkbenchViewModel {
                    selected_tab: Some(tab),
                    selected_profile: Some(cshell_domain::ProfileId::new()),
                    tabs: vec![WorkspaceTabViewModel {
                        id: tab,
                        title: "SSH".into(),
                        session_id: Some(session),
                    }],
                    reusable_ssh_sessions: if enabled { vec![session] } else { vec![] },
                    ssh_control_busy: busy,
                    ..Default::default()
                };
                for _ in 0..3 {
                    frame(&context, &mut model, size, vec![]);
                }
                let tree = frame(&context, &mut model, size, vec![]);
                let pos = button_center(&tree, "资源");
                click(&context, &mut model, size, pos);
                assert_eq!(
                    model.menu_command,
                    if enabled && !busy {
                        Some(WorkbenchMenuCommand::ServerResources)
                    } else {
                        None
                    }
                );
            }
        }
    }
}

#[test]
fn wide_toolbar_and_compact_more_copy_the_current_authenticated_channel() {
    for width in [720.0, 1280.0] {
        let context = classic_context();
        context.enable_accesskit();
        let size = egui::vec2(width, 600.0);
        let tab = cshell_domain::TabId::new();
        let session = cshell_domain::SessionId::new();
        let mut model = WorkbenchViewModel {
            selected_tab: Some(tab),
            tabs: vec![WorkspaceTabViewModel {
                id: tab,
                title: "SSH".into(),
                session_id: Some(session),
            }],
            reusable_ssh_sessions: vec![session],
            ..Default::default()
        };
        for _ in 0..2 {
            frame(&context, &mut model, size, vec![]);
        }
        let mut tree = frame(&context, &mut model, size, vec![]);
        let label = if width < 1080.0 {
            let pos = button_center(&tree, "更多");
            click(&context, &mut model, size, pos);
            for _ in 0..2 {
                tree = frame(&context, &mut model, size, vec![]);
            }
            "复制 SSH 渠道"
        } else {
            "复制渠道"
        };
        let pos = button_center(&tree, label);
        click(&context, &mut model, size, pos);
        assert_eq!(
            model.menu_command,
            Some(WorkbenchMenuCommand::CloneSshChannel(tab))
        );
    }
}

#[test]
fn each_split_identity_follows_its_own_binding_not_sidebar_selection() {
    use cshell_domain::*;
    let context = classic_context();
    context.enable_accesskit();
    let size = egui::vec2(1280.0, 800.0);
    let mut doc = WorkspaceDocument::default();
    let original = doc.tab_groups[0].id;
    let other = TabGroupId::new();
    let first = PaneId::new();
    let second = PaneId::new();
    doc.panes[0].content = WorkspacePaneContent::Split {
        axis: SplitAxis::Horizontal,
        ratio_permille: 500,
        first,
        second,
    };
    doc.panes.extend([
        WorkspacePane {
            id: first,
            content: WorkspacePaneContent::Tabs { group_id: original },
        },
        WorkspacePane {
            id: second,
            content: WorkspacePaneContent::Tabs { group_id: other },
        },
    ]);
    doc.tab_groups.push(WorkspaceTabGroup {
        id: other,
        tabs: vec![],
        active_tab: None,
    });
    let mut model = WorkbenchViewModel::default();
    for (index, target) in ["deploy@first.example:22", "admin@[2001:db8::2]:2222"]
        .into_iter()
        .enumerate()
    {
        let tab = TabId::new();
        let profile = ProfileId::new();
        doc.bindings.push(WorkspaceBinding {
            tab_id: tab,
            profile_id: Some(profile),
            title: format!("server-{index}"),
            local_program: None,
        });
        doc.tab_groups[index].tabs.push(tab);
        doc.tab_groups[index].active_tab = Some(tab);
        model.saved_ssh_profiles.push(SavedSshProfileViewModel {
            id: profile,
            name: format!("server-{index}"),
            target: target.into(),
            favorite: false,
            folder_id: None,
            kind: ProfileKind::Ssh,
        });
        model
            .ssh_tab_states
            .insert(tab, SshConnectionState::Connected);
        if index == 0 {
            model.selected_tab = Some(tab);
            model.tabs.push(WorkspaceTabViewModel {
                id: tab,
                title: "server-0".into(),
                session_id: Some(SessionId::new()),
            });
        } else {
            model.selected_profile = Some(profile);
        }
    }
    model.workspace_window_id = Some(doc.windows[0].id);
    model.workspace_document = Some(doc);
    for _ in 0..2 {
        frame(&context, &mut model, size, vec![]);
    }
    let tree = frame(&context, &mut model, size, vec![]);
    let text = tree
        .nodes
        .iter()
        .map(|(_, n)| format!("{} {}", n.label().unwrap_or(""), n.value().unwrap_or("")))
        .collect::<Vec<_>>()
        .join("\n");
    for target in [
        "配置：deploy@first.example:22",
        "配置：admin@[2001:db8::2]:2222",
    ] {
        assert!(text.contains(target), "missing {target}: {text}");
    }
    assert!(text.contains("当前输入"));
    assert_eq!(model.pane_views.len(), 2);
    for pane in &model.pane_views {
        assert!(pane.rect.width() > 100.0 && pane.rect.height() > 100.0);
        let target = if pane.tab_id == model.selected_tab {
            "配置：deploy@first.example:22"
        } else {
            "配置：admin@[2001:db8::2]:2222"
        };
        let b = tree
            .nodes
            .iter()
            .find(|(_, n)| n.value() == Some(target) || n.label() == Some(target))
            .unwrap()
            .1
            .bounds()
            .unwrap();
        assert!(
            b.x0 >= f64::from(pane.rect.min.x) - 1.0 && b.x1 <= f64::from(pane.rect.max.x) + 1.0
        );
        assert!(
            b.y1 <= f64::from(pane.rect.min.y) + 1.0,
            "host identity must not cover GPU terminal"
        );
    }
}

#[test]
fn ssh_chrome_leaves_the_gpu_terminal_canvas_transparent() {
    let context = classic_context();
    let tab = cshell_domain::TabId::new();
    let mut doc = cshell_domain::WorkspaceDocument::default();
    doc.tab_groups[0].tabs.push(tab);
    doc.tab_groups[0].active_tab = Some(tab);
    doc.bindings.push(cshell_domain::WorkspaceBinding {
        tab_id: tab,
        profile_id: None,
        title: "GPU terminal".into(),
        local_program: None,
    });
    let mut model = WorkbenchViewModel {
        workspace_window_id: Some(doc.windows[0].id),
        workspace_document: Some(doc),
        selected_tab: Some(tab),
        ..Default::default()
    };
    model
        .ssh_tab_states
        .insert(tab, SshConnectionState::Connected);
    let mut output = context.run_ui(
        egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1280.0, 800.0),
            )),
            ..Default::default()
        },
        |ui| {
            let _ = draw_workbench(ui, &mut model);
        },
    );
    output.textures_delta.clear();
    let body = model.pane_views[0].rect;
    fn check(shape: &egui::Shape, body: egui::Rect) {
        match shape {
            egui::Shape::Rect(rect) => assert!(
                !(rect.fill.a() > 0
                    && rect.rect.contains(body.center())
                    && rect.rect.width() >= body.width() * 0.8
                    && rect.rect.height() >= body.height() * 0.8),
                "opaque workbench layer would hide the GPU terminal"
            ),
            egui::Shape::Vec(shapes) => {
                for shape in shapes {
                    check(shape, body);
                }
            }
            _ => {}
        }
    }
    for shape in &output.shapes {
        check(&shape.shape, body);
    }
}

#[test]
fn local_terminal_split_button_and_toolbar_picker_select_shell_and_fit_viewports() {
    for size in [
        egui::vec2(720.0, 480.0),
        egui::vec2(900.0, 600.0),
        egui::vec2(1280.0, 800.0),
    ] {
        let context = classic_context();
        context.enable_accesskit();
        let tab = cshell_domain::TabId::new();
        let saved_local_id = cshell_domain::ProfileId::new();
        let mut model = WorkbenchViewModel {
            selected_tab: Some(tab),
            tabs: vec![WorkspaceTabViewModel {
                id: tab,
                title: "PowerShell 7".into(),
                session_id: Some(cshell_domain::SessionId::new()),
            }],
            local_shells: vec![
                LocalShellOptionViewModel {
                    name: "PowerShell 7".into(),
                    program: "C:\\Program Files\\PowerShell\\7\\pwsh.exe".into(),
                },
                LocalShellOptionViewModel {
                    name: "Command Prompt".into(),
                    program: "C:\\Windows\\System32\\cmd.exe".into(),
                },
                LocalShellOptionViewModel {
                    name: "Git Bash".into(),
                    program: "C:\\Program Files\\Git\\bin\\bash.exe".into(),
                },
            ],
            preferred_local_shell: Some("C:\\Windows\\System32\\cmd.exe".into()),
            saved_ssh_profiles: vec![SavedSshProfileViewModel {
                id: saved_local_id,
                name: "工作目录 CMD".into(),
                target: "cmd.exe".into(),
                favorite: false,
                folder_id: None,
                kind: cshell_domain::ProfileKind::Local,
            }],
            ..Default::default()
        };
        for _ in 0..2 {
            frame(&context, &mut model, size, vec![]);
        }
        let tree = frame(&context, &mut model, size, vec![]);
        // Style A split button ("新终端" + "选择终端类型") must stay readable and dispatch NewWorkspaceTab.
        let new_term_node = &tree
            .nodes
            .iter()
            .find(|(_, n)| n.role() == egui::accesskit::Role::Button && n.label() == Some("新终端"))
            .expect("tab bar 新终端 button")
            .1;
        let new_term_bounds = new_term_node.bounds().unwrap();
        assert!(
            new_term_bounds.x1 - new_term_bounds.x0 >= 32.0
                && new_term_bounds.y1 - new_term_bounds.y0 >= 26.0,
            "tab bar 新终端 button too small at {size:?}: {new_term_bounds:?}"
        );
        click(
            &context,
            &mut model,
            size,
            egui::pos2(
                ((new_term_bounds.x0 + new_term_bounds.x1) / 2.0) as f32,
                ((new_term_bounds.y0 + new_term_bounds.y1) / 2.0) as f32,
            ),
        );
        assert_eq!(
            model.menu_command.take(),
            Some(WorkbenchMenuCommand::NewWorkspaceTab)
        );

        // Open the tab bar local shell picker (bottom-most "选择终端类型" button) and pick Git Bash.
        let tree = frame(&context, &mut model, size, vec![]);
        let pickers: Vec<_> = tree
            .nodes
            .iter()
            .filter(|(_, n)| {
                n.role() == egui::accesskit::Role::Button && n.label() == Some("选择终端类型")
            })
            .map(|(_, n)| n.bounds().unwrap())
            .collect();
        assert!(
            !pickers.is_empty(),
            "expected at least one local shell picker button at {size:?}"
        );
        for bounds in &pickers {
            let width = bounds.x1 - bounds.x0;
            let height = bounds.y1 - bounds.y0;
            assert!(
                width >= 26.0 && height >= 26.0,
                "local shell picker button hit target too small at {size:?}: {bounds:?}"
            );
        }
        let tab_chevron = pickers
            .iter()
            .copied()
            .max_by(|a, b| a.y0.total_cmp(&b.y0))
            .expect("tab bar local shell dropdown button");
        let chevron_bounds = tab_chevron;
        click(
            &context,
            &mut model,
            size,
            egui::pos2(
                ((chevron_bounds.x0 + chevron_bounds.x1) / 2.0) as f32,
                ((chevron_bounds.y0 + chevron_bounds.y1) / 2.0) as f32,
            ),
        );
        let _ = frame(&context, &mut model, size, vec![]);
        let menu_tree = frame(&context, &mut model, size, vec![]);
        assert!(
            menu_tree
                .nodes
                .iter()
                .any(|(_, n)| n.label() == Some("✓ Command Prompt（默认）")),
            "preferred local shell should be marked active"
        );
        let git_bash = button_center(&menu_tree, "Git Bash");
        click(&context, &mut model, size, git_bash);
        assert_eq!(
            model.menu_command.take(),
            Some(WorkbenchMenuCommand::OpenLocalShellIndex(2))
        );
    }
}

#[test]
fn unsupported_daemon_disables_direct_local_shell_choices_and_degrades_to_default_shell() {
    let size = egui::vec2(1280.0, 720.0);
    let context = classic_context();
    context.enable_accesskit();
    let tab = cshell_domain::TabId::new();
    let mut model = WorkbenchViewModel {
        selected_tab: Some(tab),
        tabs: vec![WorkspaceTabViewModel {
            id: tab,
            title: "本地终端".into(),
            session_id: Some(cshell_domain::SessionId::new()),
        }],
        local_shells: vec![
            LocalShellOptionViewModel {
                name: "PowerShell 7".into(),
                program: "C:\\Program Files\\PowerShell\\7\\pwsh.exe".into(),
            },
            LocalShellOptionViewModel {
                name: "Command Prompt".into(),
                program: "C:\\Windows\\System32\\cmd.exe".into(),
            },
            LocalShellOptionViewModel {
                name: "Git Bash".into(),
                program: "C:\\Program Files\\Git\\bin\\bash.exe".into(),
            },
        ],
        preferred_local_shell: Some("C:\\Windows\\System32\\cmd.exe".into()),
        discovered_local_shell_supported: Some(false),
        ..Default::default()
    };
    for _ in 0..2 {
        frame(&context, &mut model, size, vec![]);
    }
    let tree = frame(&context, &mut model, size, vec![]);
    let tab_chevron = &tree
        .nodes
        .iter()
        .filter(|(_, n)| {
            n.role() == egui::accesskit::Role::Button && n.label() == Some("选择终端类型")
        })
        .max_by(|(_, a), (_, b)| a.bounds().unwrap().y0.total_cmp(&b.bounds().unwrap().y0))
        .expect("tab bar local shell dropdown button")
        .1;
    let chevron_bounds = tab_chevron.bounds().unwrap();
    click(
        &context,
        &mut model,
        size,
        egui::pos2(
            ((chevron_bounds.x0 + chevron_bounds.x1) / 2.0) as f32,
            ((chevron_bounds.y0 + chevron_bounds.y1) / 2.0) as f32,
        ),
    );
    let _ = frame(&context, &mut model, size, vec![]);
    let menu_tree = frame(&context, &mut model, size, vec![]);
    let git_bash_node = &menu_tree
        .nodes
        .iter()
        .find(|(_, n)| n.role() == egui::accesskit::Role::Button && n.label() == Some("Git Bash"))
        .expect("disabled Git Bash item")
        .1;
    assert!(
        git_bash_node.is_disabled(),
        "discovered shell item must be disabled when daemon does not support direct selection"
    );
    // Default local shell entry remains enabled and dispatches NewWorkspaceTab.
    let default_center = button_center(&menu_tree, "默认本地终端");
    click(&context, &mut model, size, default_center);
    assert_eq!(
        model.menu_command.take(),
        Some(WorkbenchMenuCommand::NewWorkspaceTab)
    );

    // Re-open the dropdown and verify clicking a disabled discovered shell emits no command.
    let _ = frame(&context, &mut model, size, vec![]);
    click(
        &context,
        &mut model,
        size,
        egui::pos2(
            ((chevron_bounds.x0 + chevron_bounds.x1) / 2.0) as f32,
            ((chevron_bounds.y0 + chevron_bounds.y1) / 2.0) as f32,
        ),
    );
    let _ = frame(&context, &mut model, size, vec![]);
    let reopened_tree = frame(&context, &mut model, size, vec![]);
    let git_bash_bounds = reopened_tree
        .nodes
        .iter()
        .find(|(_, n)| n.role() == egui::accesskit::Role::Button && n.label() == Some("Git Bash"))
        .expect("disabled Git Bash item on reopen")
        .1
        .bounds()
        .unwrap();
    click(
        &context,
        &mut model,
        size,
        egui::pos2(
            ((git_bash_bounds.x0 + git_bash_bounds.x1) / 2.0) as f32,
            ((git_bash_bounds.y0 + git_bash_bounds.y1) / 2.0) as f32,
        ),
    );
    assert_eq!(model.menu_command.take(), None);
}

#[test]
fn tab_bar_blank_double_click_xshell_close_menu_and_confirm_modal_work_end_to_end() {
    use cshell_domain::*;

    fn double_click(
        context: &egui::Context,
        model: &mut WorkbenchViewModel,
        size: egui::Vec2,
        pos: egui::Pos2,
    ) {
        click(context, model, size, pos);
        click(context, model, size, pos);
    }

    fn right_click(
        context: &egui::Context,
        model: &mut WorkbenchViewModel,
        size: egui::Vec2,
        pos: egui::Pos2,
    ) {
        frame(
            context,
            model,
            size,
            vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Secondary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Secondary,
                    pressed: false,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
        );
    }

    let size = egui::vec2(1280.0, 720.0);
    let context = classic_context();
    context.enable_accesskit();

    let mut doc = WorkspaceDocument::default();
    let group_id = doc.tab_groups[0].id;
    let tabs = [TabId::new(), TabId::new(), TabId::new()];
    let mut model = WorkbenchViewModel {
        selected_tab: Some(tabs[1]),
        workspace_window_id: Some(doc.windows[0].id),
        ..Default::default()
    };
    for (idx, tab) in tabs.iter().enumerate() {
        let title = format!("tab-{idx}");
        doc.tab_groups[0].tabs.push(*tab);
        doc.bindings.push(WorkspaceBinding {
            tab_id: *tab,
            profile_id: None,
            title: title.clone(),
            local_program: None,
        });
        model.tabs.push(WorkspaceTabViewModel {
            id: *tab,
            title,
            session_id: Some(SessionId::new()),
        });
    }
    doc.tab_groups[0].active_tab = Some(tabs[1]);
    model.disconnected_tabs.insert(tabs[2]);
    model.workspace_document = Some(doc);

    for _ in 0..2 {
        frame(&context, &mut model, size, vec![]);
    }
    let tree = frame(&context, &mut model, size, vec![]);

    // 1) Double-clicking a tab title must NOT open a new local terminal.
    let tab1_center = button_center(&tree, "tab-1");
    double_click(&context, &mut model, size, tab1_center);
    assert_eq!(model.menu_command.take(), None);

    // Advance synthetic egui time past the double-click window before starting a new double-click.
    let _ = context.run_ui(
        egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, size)),
            time: Some(1.0),
            ..Default::default()
        },
        |ui| {
            let _ = draw_workbench(ui, &mut model);
        },
    );

    // 2) Double-clicking the blank tab strip area dispatches NewWorkspaceTabInGroup(group_id).
    let blank_bounds = tree
        .nodes
        .iter()
        .find(|(_, n)| n.label() == Some("标签栏空白区域"))
        .expect("blank tab strip region")
        .1
        .bounds()
        .unwrap();
    let blank_center = egui::pos2(
        ((blank_bounds.x0 + blank_bounds.x1) / 2.0) as f32,
        ((blank_bounds.y0 + blank_bounds.y1) / 2.0) as f32,
    );
    double_click(&context, &mut model, size, blank_center);
    assert_eq!(
        model.menu_command.take(),
        Some(WorkbenchMenuCommand::NewWorkspaceTabInGroup(group_id))
    );

    // 3) Right-clicking the middle tab exposes all Xshell-style close actions and dispatches Other.
    right_click(&context, &mut model, size, tab1_center);
    let _ = frame(&context, &mut model, size, vec![]);
    let menu_tree = frame(&context, &mut model, size, vec![]);
    for label in [
        "关闭标签",
        "关闭其他标签页",
        "关闭左侧标签页",
        "关闭右侧标签页",
        "关闭已断开的标签页",
        "关闭所有标签页",
    ] {
        let node = &menu_tree
            .nodes
            .iter()
            .find(|(_, n)| n.role() == egui::accesskit::Role::Button && n.label() == Some(label))
            .unwrap_or_else(|| panic!("missing tab context item {label}"))
            .1;
        assert!(
            !node.is_disabled(),
            "{label} should be enabled on middle tab"
        );
    }
    let close_other = button_center(&menu_tree, "关闭其他标签页");
    click(&context, &mut model, size, close_other);
    assert_eq!(
        model.menu_command.take(),
        Some(WorkbenchMenuCommand::CloseWorkspaceTabs(
            TabCloseScope::Other(tabs[1])
        ))
    );

    // 4) Boundary check: first tab disables "关闭左侧标签页".
    let tree = frame(&context, &mut model, size, vec![]);
    let tab0_center = button_center(&tree, "tab-0");
    right_click(&context, &mut model, size, tab0_center);
    let _ = frame(&context, &mut model, size, vec![]);
    let first_menu = frame(&context, &mut model, size, vec![]);
    let close_left = &first_menu
        .nodes
        .iter()
        .find(|(_, n)| {
            n.role() == egui::accesskit::Role::Button && n.label() == Some("关闭左侧标签页")
        })
        .expect("关闭左侧标签页")
        .1;
    assert!(close_left.is_disabled());

    // 5) Batch close confirmation modal defaults focus to "确认关闭": Enter confirms, Escape cancels.
    let scope = TabCloseScope::All(Some(group_id));
    model.confirm_batch_close = Some(BatchCloseConfirmState {
        scope,
        title: "关闭所有标签页？".into(),
        total_tabs: 3,
        active_sessions: 2,
        refreshed_notice: None,
        focus_requested: true,
    });
    let _ = frame(&context, &mut model, size, vec![]);
    let _ = frame(
        &context,
        &mut model,
        size,
        vec![
            egui::Event::Key {
                key: egui::Key::Enter,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            },
            egui::Event::Key {
                key: egui::Key::Enter,
                physical_key: None,
                pressed: false,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            },
        ],
    );
    assert!(model.confirm_batch_close.is_none());
    assert_eq!(
        model.menu_command.take(),
        Some(WorkbenchMenuCommand::ConfirmCloseWorkspaceTabs(scope))
    );

    // 6) Narrow split pane degrades Style A split button to compact width while staying in bounds.
    let narrow_ctx = classic_context();
    narrow_ctx.enable_accesskit();
    let narrow_size = egui::vec2(720.0, 520.0);
    let mut split_doc = WorkspaceDocument::default();
    let g1 = split_doc.tab_groups[0].id;
    let g2 = TabGroupId::new();
    let p1 = PaneId::new();
    let p2 = PaneId::new();
    split_doc.panes[0].content = WorkspacePaneContent::Split {
        axis: SplitAxis::Horizontal,
        ratio_permille: 500,
        first: p1,
        second: p2,
    };
    split_doc.panes.extend([
        WorkspacePane {
            id: p1,
            content: WorkspacePaneContent::Tabs { group_id: g1 },
        },
        WorkspacePane {
            id: p2,
            content: WorkspacePaneContent::Tabs { group_id: g2 },
        },
    ]);
    split_doc.tab_groups.push(WorkspaceTabGroup {
        id: g2,
        tabs: vec![],
        active_tab: None,
    });
    let mut narrow_model = WorkbenchViewModel {
        sidebar_hidden: true,
        workspace_window_id: Some(split_doc.windows[0].id),
        workspace_document: Some(split_doc),
        ..Default::default()
    };
    for _ in 0..2 {
        frame(&narrow_ctx, &mut narrow_model, narrow_size, vec![]);
    }
    let narrow_tree = frame(&narrow_ctx, &mut narrow_model, narrow_size, vec![]);
    let compact_buttons: Vec<_> = narrow_tree
        .nodes
        .iter()
        .filter(|(_, n)| n.role() == egui::accesskit::Role::Button && n.label() == Some("新终端"))
        .map(|(_, n)| n.bounds().unwrap())
        .collect();
    assert_eq!(compact_buttons.len(), 2);
    for b in compact_buttons {
        let w = b.x1 - b.x0;
        assert!(
            (30.0..=76.0).contains(&w) && b.x0 >= 0.0 && b.x1 <= f64::from(narrow_size.x),
            "unexpected Style A button bounds in narrow split: {b:?}"
        );
    }
    let compact_pickers: Vec<_> = narrow_tree
        .nodes
        .iter()
        .filter(|(_, n)| {
            n.role() == egui::accesskit::Role::Button
                && n.label() == Some("选择终端类型")
                && n.bounds().is_some_and(|b| b.y0 > 60.0)
        })
        .map(|(_, n)| n.bounds().unwrap())
        .collect();
    assert_eq!(compact_pickers.len(), 2);
    for b in compact_pickers {
        let w = b.x1 - b.x0;
        let h = b.y1 - b.y0;
        assert!(
            w >= 24.0 && h >= 26.0 && b.x0 >= 0.0 && b.x1 <= f64::from(narrow_size.x),
            "narrow split picker button hit target too small or clipped: {b:?}"
        );
    }
}

#[test]
fn split_pane_local_shell_picker_targets_clicked_group() {
    use cshell_domain::*;

    let context = classic_context();
    context.enable_accesskit();
    let size = egui::vec2(1280.0, 760.0);

    let mut doc = WorkspaceDocument::default();
    let g1 = doc.tab_groups[0].id;
    let g2 = TabGroupId::new();
    let p1 = PaneId::new();
    let p2 = PaneId::new();
    let t1 = TabId::new();
    let t2 = TabId::new();
    doc.panes[0].content = WorkspacePaneContent::Split {
        axis: SplitAxis::Horizontal,
        ratio_permille: 500,
        first: p1,
        second: p2,
    };
    doc.panes.extend([
        WorkspacePane {
            id: p1,
            content: WorkspacePaneContent::Tabs { group_id: g1 },
        },
        WorkspacePane {
            id: p2,
            content: WorkspacePaneContent::Tabs { group_id: g2 },
        },
    ]);
    doc.tab_groups[0].tabs = vec![t1];
    doc.tab_groups[0].active_tab = Some(t1);
    doc.tab_groups.push(WorkspaceTabGroup {
        id: g2,
        tabs: vec![t2],
        active_tab: Some(t2),
    });
    doc.bindings.extend([
        WorkspaceBinding {
            tab_id: t1,
            profile_id: None,
            title: "Pane 1".into(),
            local_program: None,
        },
        WorkspaceBinding {
            tab_id: t2,
            profile_id: None,
            title: "Pane 2".into(),
            local_program: None,
        },
    ]);
    // g1 is focused; we will interact with g2's (unfocused right pane) picker.
    doc.windows[0].focused_group = g1;
    let saved_local_id = ProfileId::new();
    let mut model = WorkbenchViewModel {
        sidebar_hidden: true,
        selected_tab: Some(t1),
        workspace_window_id: Some(doc.windows[0].id),
        workspace_document: Some(doc),
        tabs: vec![
            WorkspaceTabViewModel {
                id: t1,
                title: "Pane 1".into(),
                session_id: Some(SessionId::new()),
            },
            WorkspaceTabViewModel {
                id: t2,
                title: "Pane 2".into(),
                session_id: Some(SessionId::new()),
            },
        ],
        local_shells: vec![
            LocalShellOptionViewModel {
                name: "PowerShell 7".into(),
                program: "C:\\Program Files\\PowerShell\\7\\pwsh.exe".into(),
            },
            LocalShellOptionViewModel {
                name: "Command Prompt".into(),
                program: "C:\\Windows\\System32\\cmd.exe".into(),
            },
            LocalShellOptionViewModel {
                name: "Git Bash".into(),
                program: "C:\\Program Files\\Git\\bin\\bash.exe".into(),
            },
        ],
        saved_ssh_profiles: vec![SavedSshProfileViewModel {
            id: saved_local_id,
            name: "Dev WSL".into(),
            target: "wsl.exe".into(),
            favorite: false,
            folder_id: None,
            kind: ProfileKind::Local,
        }],
        discovered_local_shell_supported: Some(true),
        ..Default::default()
    };

    for _ in 0..2 {
        frame(&context, &mut model, size, vec![]);
    }
    let tree = frame(&context, &mut model, size, vec![]);
    // Rightmost tab-strip "选择终端类型" button belongs to unfocused right pane g2.
    let g2_chevron = tree
        .nodes
        .iter()
        .filter(|(_, n)| {
            n.role() == egui::accesskit::Role::Button
                && n.label() == Some("选择终端类型")
                && n.bounds().is_some_and(|b| b.y0 > 60.0)
        })
        .max_by(|(_, a), (_, b)| a.bounds().unwrap().x0.total_cmp(&b.bounds().unwrap().x0))
        .expect("right split pane local shell picker")
        .1
        .bounds()
        .unwrap();
    let g2_chevron_center = egui::pos2(
        ((g2_chevron.x0 + g2_chevron.x1) / 2.0) as f32,
        ((g2_chevron.y0 + g2_chevron.y1) / 2.0) as f32,
    );

    // 1) Discovered shell choice in g2 emits OpenLocalShellInGroup(2, g2).
    click(&context, &mut model, size, g2_chevron_center);
    let _ = frame(&context, &mut model, size, vec![]);
    let menu_tree = frame(&context, &mut model, size, vec![]);
    let git_bash = button_center(&menu_tree, "Git Bash");
    click(&context, &mut model, size, git_bash);
    assert_eq!(
        model.menu_command.take(),
        Some(WorkbenchMenuCommand::OpenLocalShellInGroup(2, g2))
    );

    // 2) Saved local profile choice in g2 emits OpenSavedProfileInGroup(saved_local_id, g2).
    let _ = frame(&context, &mut model, size, vec![]);
    click(&context, &mut model, size, g2_chevron_center);
    let _ = frame(&context, &mut model, size, vec![]);
    let menu_tree = frame(&context, &mut model, size, vec![]);
    let saved_btn = button_center(&menu_tree, "Dev WSL");
    click(&context, &mut model, size, saved_btn);
    assert_eq!(
        model.menu_command.take(),
        Some(WorkbenchMenuCommand::OpenSavedProfileInGroup(
            saved_local_id,
            g2
        ))
    );

    // 3) Degraded daemon "默认本地终端" in g2 emits NewWorkspaceTabInGroup(g2).
    model.discovered_local_shell_supported = Some(false);
    let _ = frame(&context, &mut model, size, vec![]);
    click(&context, &mut model, size, g2_chevron_center);
    let _ = frame(&context, &mut model, size, vec![]);
    let menu_tree = frame(&context, &mut model, size, vec![]);
    let default_btn = button_center(&menu_tree, "默认本地终端");
    click(&context, &mut model, size, default_btn);
    assert_eq!(
        model.menu_command.take(),
        Some(WorkbenchMenuCommand::NewWorkspaceTabInGroup(g2))
    );
}

#[test]
fn top_session_and_toolbar_more_menus_scope_batch_close_to_focused_group() {
    use cshell_domain::*;

    let context = classic_context();
    context.enable_accesskit();
    let size = egui::vec2(1280.0, 760.0);

    let mut doc = WorkspaceDocument::default();
    let g1 = doc.tab_groups[0].id;
    let g2 = TabGroupId::new();
    let p1 = PaneId::new();
    let p2 = PaneId::new();
    let t1 = TabId::new();
    let t2 = TabId::new();
    let t3 = TabId::new();
    doc.panes[0].content = WorkspacePaneContent::Split {
        axis: SplitAxis::Horizontal,
        ratio_permille: 500,
        first: p1,
        second: p2,
    };
    doc.panes.extend([
        WorkspacePane {
            id: p1,
            content: WorkspacePaneContent::Tabs { group_id: g1 },
        },
        WorkspacePane {
            id: p2,
            content: WorkspacePaneContent::Tabs { group_id: g2 },
        },
    ]);
    // g1 has only 1 running tab; g2 has 1 running tab + 1 disconnected tab.
    doc.tab_groups[0].tabs = vec![t1];
    doc.tab_groups[0].active_tab = Some(t1);
    doc.tab_groups.push(WorkspaceTabGroup {
        id: g2,
        tabs: vec![t2, t3],
        active_tab: Some(t2),
    });
    doc.bindings.extend([
        WorkspaceBinding {
            tab_id: t1,
            profile_id: None,
            title: "G1-Run".into(),
            local_program: None,
        },
        WorkspaceBinding {
            tab_id: t2,
            profile_id: None,
            title: "G2-Run".into(),
            local_program: None,
        },
        WorkspaceBinding {
            tab_id: t3,
            profile_id: None,
            title: "G2-Disc".into(),
            local_program: None,
        },
    ]);
    doc.windows[0].focused_group = g1;

    let mut model = WorkbenchViewModel {
        sidebar_hidden: true,
        selected_tab: Some(t1),
        workspace_window_id: Some(doc.windows[0].id),
        workspace_document: Some(doc),
        tabs: vec![
            WorkspaceTabViewModel {
                id: t1,
                title: "G1-Run".into(),
                session_id: Some(SessionId::new()),
            },
            WorkspaceTabViewModel {
                id: t2,
                title: "G2-Run".into(),
                session_id: Some(SessionId::new()),
            },
            WorkspaceTabViewModel {
                id: t3,
                title: "G2-Disc".into(),
                session_id: None,
            },
        ],
        disconnected_tabs: std::collections::BTreeSet::from([t3]),
        ..Default::default()
    };

    let assert_menu_states = |ctx: &egui::Context,
                              m: &mut WorkbenchViewModel,
                              trigger: &str,
                              expect_other_disabled: bool,
                              expect_disc_disabled: bool| {
        let base = frame(ctx, m, size, vec![]);
        let trigger_pos = button_center(&base, trigger);
        click(ctx, m, size, trigger_pos);
        let _ = frame(ctx, m, size, vec![]);
        let menu = frame(ctx, m, size, vec![]);
        let find_disabled = |label: &str| {
            menu.nodes
                .iter()
                .find(|(_, n)| {
                    n.role() == egui::accesskit::Role::Button && n.label() == Some(label)
                })
                .unwrap_or_else(|| panic!("menu {trigger} should contain {label}"))
                .1
                .is_disabled()
        };
        assert_eq!(
            find_disabled("关闭其他标签页"),
            expect_other_disabled,
            "{trigger} -> 关闭其他标签页 disabled mismatch"
        );
        assert_eq!(
            find_disabled("关闭已断开的标签页"),
            expect_disc_disabled,
            "{trigger} -> 关闭已断开的标签页 disabled mismatch"
        );
        assert!(
            !find_disabled("关闭所有标签页"),
            "{trigger} -> 关闭所有标签页 should remain enabled"
        );
        // Close popup via Escape so subsequent menu openings start clean.
        let _ = frame(
            ctx,
            m,
            size,
            vec![
                egui::Event::Key {
                    key: egui::Key::Escape,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: egui::Modifiers::NONE,
                },
                egui::Event::Key {
                    key: egui::Key::Escape,
                    physical_key: None,
                    pressed: false,
                    repeat: false,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
        );
    };

    for _ in 0..2 {
        frame(&context, &mut model, size, vec![]);
    }
    // Focused on g1 (single running tab): both "关闭其他标签页" and "关闭已断开的标签页" must be disabled.
    assert_menu_states(&context, &mut model, "会话", true, true);
    assert_menu_states(&context, &mut model, "更多", true, true);

    // Switch focus to g2 (2 tabs, 1 disconnected): both must now be enabled.
    model.workspace_document.as_mut().unwrap().windows[0].focused_group = g2;
    model.selected_tab = Some(t2);
    let _ = frame(&context, &mut model, size, vec![]);
    assert_menu_states(&context, &mut model, "会话", false, false);
    assert_menu_states(&context, &mut model, "更多", false, false);

    // Refreshed batch-close confirmation notice renders visibly in the modal.
    model.confirm_batch_close = Some(BatchCloseConfirmState {
        scope: TabCloseScope::All(Some(g2)),
        title: "关闭所有标签页？".into(),
        total_tabs: 2,
        active_sessions: 1,
        refreshed_notice: Some("目标标签页或运行中会话已变化，请重新核对后再确认关闭。".into()),
        focus_requested: true,
    });
    let modal_tree = frame(&context, &mut model, size, vec![]);
    assert!(
        modal_tree.nodes.iter().any(|(_, n)| {
            n.value()
                .is_some_and(|v| v.contains("目标标签页或运行中会话已变化"))
                || n.label()
                    .is_some_and(|v| v.contains("目标标签页或运行中会话已变化"))
        }),
        "refreshed batch-close warning should be visible in confirmation dialog"
    );
}
