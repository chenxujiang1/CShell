#![cfg_attr(all(windows, not(test)), windows_subsystem = "windows")]

mod app_icon;
mod clipboard_connection;
mod clipboard_policy;
mod command_center;
mod command_workspace;
mod connection_cancel;
mod credential_package;
mod cursor_blink;
mod daemon_connection;
mod daemon_input;
mod diagnostics;
mod display_settings;
mod download_connection;
mod download_panel;
mod file_task_transport;
mod host_ca_connection;
mod host_ca_panel;
mod host_group_connection;
mod host_group_panel;
mod host_key_prompt;
mod interaction_regressions;
#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::field_reassign_with_default
)]
mod interactive_workbench_gate;
mod jump_reuse_panel;
mod keyboard_auth;
mod local_drop;
mod managed_keys_panel;
mod mixed_connection;
mod mixed_panel;
mod mixed_results_panel;
mod mixed_retry_panel;
mod output_analysis_connection;
mod output_analysis_panel;
mod output_archive_connection;
mod output_archive_panel;
mod output_merge_connection;
mod output_merge_panel;
mod output_search_connection;
mod output_search_panel;
mod output_workspace_connection;
mod output_workspace_panel;
mod profile_batch_connection;
mod profile_batch_panel;
mod profile_connection;
mod profile_export;
mod profile_panel;
mod quick_command_connection;
mod replay_worker;
mod script_authoring_panel;
mod script_live_panel;
mod secret_edit;
mod server_resources;
mod sftp_connection;
mod sftp_panel;
mod sftp_settings;
mod sftp_window;
mod shell_history_panel;
mod ssh_provider_panel;
mod ssh_session_controls;
mod sync_input;
mod tab_activity;
mod task_connection;
mod task_definition_editor;
mod task_panel;
mod task_results_panel;
mod terminal_accessibility;
mod terminal_appearance;
mod terminal_clipboard;
mod terminal_clipboard_settings;
mod terminal_ime;
#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::field_reassign_with_default
)]
mod terminal_keyboard_tests;
mod terminal_mouse;
mod terminal_policy_connection;
mod terminal_policy_panel;
mod terminal_reading;
mod terminal_reconnect;
mod terminal_scrollback;
mod terminal_search;
mod terminal_tools_connection;
mod terminal_tools_panel;
mod terminal_upload;
mod tunnel_connection;
mod tunnel_panel;
mod ui_fonts;
#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::field_reassign_with_default
)]
mod ui_layout_gate;
mod upload_connection;
mod upload_panel;
mod vault_panel;
mod visual_corpus;
mod window_e2e;
mod workbench_navigation;
mod workbench_settings;
mod workspace_connection;
mod workspace_model;
mod workspace_recovery_panel;
mod zmodem_connection;
mod zmodem_panel;
mod zmodem_settings;

use cshell_domain::{InputAction, KeyCode, KeyEvent, Modifiers, SessionId};
use cshell_ipc::{HistorySearchDirection, MAX_TERMINAL_INPUT_BYTES};
use cshell_render::{
    EguiFrame, LogDecorations, LogReflowLayout, LogReflowRequest, LogScrollbarState,
    LogSearchMatch, LogSourceId, LogSurfaceError, LogSurfaceModel, MAX_TERMINAL_SEARCH_QUERY_BYTES,
    RenderOutcome, TerminalCellPoint, TerminalDecorations, TerminalSelection,
    TerminalSelectionMode, TerminalSurfaceModel, TerminalTheme, TerminalViewport, WindowRenderer,
    WindowRendererError, validate_terminal_search_query,
};
use cshell_ui::{WorkbenchMenuCommand, WorkbenchViewModel};
use cursor_blink::CursorBlinkState;
use daemon_connection::{
    DesktopConnectionConfig, DesktopDaemonConnection, DesktopHistorySearchRequest,
    DesktopHistorySearchResponse,
};
use profile_connection::DesktopProfileConnection;
use profile_panel::ProfilePanel;
use sftp_connection::DesktopSftpConnection;
use sftp_panel::SftpPanel;
use std::error::Error;
use std::sync::Arc;
use terminal_search::{TerminalSearchRequest, TerminalSearchWorker};
use tracing::info;
use winit::application::ApplicationHandler;
use winit::event::{ElementState, Ime, MouseButton, MouseScrollDelta, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
use winit::keyboard::{Key, ModifiersState, NamedKey};
use winit::window::{Window, WindowAttributes, WindowId};

enum DesktopEvent {
    AccessKit(egui_winit::accesskit_winit::Event),
}

impl From<egui_winit::accesskit_winit::Event> for DesktopEvent {
    fn from(event: egui_winit::accesskit_winit::Event) -> Self {
        Self::AccessKit(event)
    }
}

const SESSION_LOG_ARGUMENT: &str = "--session-log";
#[cfg(test)]
const TERMINAL_MULTI_CLICK_INTERVAL: std::time::Duration = std::time::Duration::from_millis(500);

#[derive(Default)]
struct TerminalClickState {
    last: Option<(std::time::Instant, TerminalCellPoint)>,
    count: u8,
    last_position: Option<winit::dpi::PhysicalPosition<f64>>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct BatchCloseTargetSnapshot {
    tab: cshell_domain::TabId,
    session: Option<SessionId>,
    active: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct PendingBatchCloseConfirm {
    scope: cshell_ui::TabCloseScope,
    keep: Option<cshell_domain::TabId>,
    targets: Vec<BatchCloseTargetSnapshot>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct PendingWorkspaceTabClose {
    tab: cshell_domain::TabId,
    session: SessionId,
    connection_id: u64,
}

#[derive(Default)]
struct DesktopApp {
    // Outer None means no saved transition; inner None means terminal focus.
    focus_before_deactivate: Option<Option<egui::Id>>,
    terminal_ui_regions: Vec<egui::Rect>,
    keyboard_auth: keyboard_auth::Dialog,
    zmodem: zmodem_panel::Panel,
    terminal_upload: terminal_upload::Panel,
    drop_position: DropPosition,
    accesskit_proxy: Option<EventLoopProxy<DesktopEvent>>,
    window: Option<Arc<Window>>,
    renderer: Option<WindowRenderer>,
    display_settings_path: Option<std::path::PathBuf>,
    saved_font_pixels: Option<u16>,
    workbench_settings_path: Option<std::path::PathBuf>,
    saved_workbench_layout: Option<cshell_ui::workbench_layout::Layout>,
    egui_context: egui::Context,
    egui_state: Option<egui_winit::State>,
    egui_repaint_deadline: Option<std::time::Instant>,
    last_renderer_attempt: Option<std::time::Instant>,
    renderer_recovery: RendererRecoveryState,
    renderer_needs_font_upload: bool,
    view_model: WorkbenchViewModel,
    ssh_targets: std::collections::BTreeMap<SessionId, cshell_ipc::SessionSshTarget>,
    daemon: Option<DesktopDaemonConnection>,
    profiles: Option<DesktopProfileConnection>,
    profile_panel: ProfilePanel,
    host_groups: Option<Arc<host_group_connection::HostGroupConnection>>,
    host_panel: host_group_panel::HostGroupPanel,
    last_host_stamp: Option<(u64, bool)>,
    tasks: Option<Arc<task_connection::TaskConnection>>,
    task_panel: task_panel::TaskPanel,
    last_task_stamp: Option<(u64, bool)>,
    sftp: Option<DesktopSftpConnection>,
    sftp_tabs: sftp_window::SftpTabs,
    sftp_panel: SftpPanel,
    sftp_window: Option<sftp_window::SftpWindow>,
    sftp_session: Option<SessionId>,
    last_sftp_generation: Option<u64>,
    tunnel_panel: tunnel_panel::TunnelPanel,
    last_tunnel_generation: Option<u64>,
    host_ca_panel: host_ca_panel::HostCaPanel,
    last_host_ca_generation: Option<u64>,
    ssh_provider_panel: ssh_provider_panel::SshProviderPanel,
    last_ssh_provider_generation: Option<u64>,
    profile_batch_panel: profile_batch_panel::ProfileBatchPanel,
    last_profile_batch_generation: Option<u64>,
    terminal_tools_panel: terminal_tools_panel::TerminalToolsPanel,
    resources: server_resources::Panel,
    resource_occluded: bool,
    highlight_worker: Option<cshell_render::HighlightWorker>,
    highlight_attempted: bool,
    last_highlight_generation: u64,
    clipboard: Option<clipboard_connection::DesktopClipboardConnection>,
    last_clipboard_generation: Option<u64>,
    clipboard_policy: Option<clipboard_policy::DesktopClipboardPolicy>,
    last_clipboard_policy_generation: Option<u64>,
    pending_tab: Option<SessionId>,
    workspace: workspace_model::DesktopWorkspace,
    opened_sessions: Arc<std::sync::Mutex<std::collections::BTreeSet<SessionId>>>,
    workspace_connection: Option<Arc<workspace_connection::WorkspaceConnection>>,
    workspace_recovery_panel: workspace_recovery_panel::WorkspaceRecoveryPanel,
    workspace_runtime_busy: bool,
    transfer_group_to: Option<Vec<cshell_domain::TabId>>,
    retry_workspace_windows: bool,
    workspace_config: Option<DesktopConnectionConfig>,
    workspace_loaded: bool,
    pane_daemons: std::collections::BTreeMap<cshell_domain::TabId, DesktopDaemonConnection>,
    sync_daemons: std::collections::BTreeMap<cshell_domain::TabId, DesktopDaemonConnection>,
    sync_input: Option<Arc<std::sync::Mutex<sync_input::DesktopSyncInput>>>,
    last_sync_view: Option<sync_input::DesktopSyncViewStamp>,
    tab_activity: tab_activity::TabActivity,
    daemon_config: Option<DesktopConnectionConfig>,
    workspace_layout_error: Option<String>,
    closing_workspace_tab: Option<PendingWorkspaceTabClose>,
    closing_daemon: Option<DesktopDaemonConnection>,
    terminate_connection_id: Option<u64>,
    pending_close_tabs: std::collections::VecDeque<cshell_domain::TabId>,
    pending_batch_close_confirm: Option<PendingBatchCloseConfirm>,
    ssh_control: Option<ssh_session_controls::PendingSshControl>,
    ssh_tab_states: Arc<
        std::sync::Mutex<
            std::collections::BTreeMap<cshell_domain::TabId, cshell_ui::SshConnectionState>,
        >,
    >,
    current_workspace_tab: Option<cshell_domain::TabId>,
    cached_tab_views: std::collections::BTreeMap<cshell_domain::TabId, CachedTabView>,
    terminal_surface: TerminalSurfaceModel,
    terminal_decorations: TerminalDecorations,
    terminal_accessibility: terminal_accessibility::TerminalAccessibilityState,
    terminal_search: Option<TerminalSearchWorker>,
    terminal_search_open: bool,
    terminal_search_focus_requested: bool,
    terminal_search_query: String,
    terminal_search_options: cshell_render::TerminalSearchOptions,
    terminal_search_error: Option<String>,
    terminal_search_revision: u64,
    terminal_search_requested_generation: Option<u64>,
    log_surface: Option<LogSurfaceModel>,
    terminal_scrollback: bool,
    terminal_reading: terminal_reading::State,
    log_decorations: LogDecorations,
    submitted_history_search: Option<Arc<DesktopHistorySearchResponse>>,
    history_search_direction: Option<HistorySearchDirection>,
    submitted_log_page: Option<(LogSourceId, u64)>,
    log_reflow: Option<LogReflowWorker>,
    terminal_viewport: Option<TerminalViewport>,
    viewport_rows: u16,
    cursor_position: Option<winit::dpi::PhysicalPosition<f64>>,
    terminal_selecting: bool,
    select_all_key: Option<winit::keyboard::PhysicalKey>,
    terminal_click: TerminalClickState,
    terminal_clipboard: terminal_clipboard::State,
    command_center: command_center::State,
    terminal_mouse: terminal_mouse::State,
    terminal_ime: terminal_ime::State,
    terminal_reconnect: terminal_reconnect::State,
    pending_paste: Option<PendingPaste>,
    pending_ambiguous_drop: Option<PendingAmbiguousDrop>,
    wheel_row_accumulator: f64,
    modifiers: ModifiersState,
    cursor_blink: CursorBlinkState,
    window_active: bool,
    key_picker_focus_deferred: bool,
    window_e2e: Option<window_e2e::WindowE2e>,
    transfer_to: Option<(cshell_domain::TabId, cshell_domain::WorkspaceWindowId)>,
    terminal_frame_presented: bool,
    secondary_window: bool,
    profile_theme_generation: Option<u64>,
    profile_policy_stamp: Option<(u64, u64, u64)>,
    terminal_policy_panel: terminal_policy_panel::TerminalPolicyPanel,
    pending_terminal_context: Option<std::sync::Arc<cshell_application::TerminalResolutionReport>>,
    pending_preferred_local_shell: Option<(cshell_domain::TabId, String)>,
    pending_launch_local_program: Option<(cshell_domain::TabId, SessionLocalTarget)>,
    session_local_programs: std::collections::BTreeMap<SessionId, SessionLocalTarget>,
    saved_profiles_generation: Option<u64>,
    default_terminal_theme: TerminalTheme,
    profile_themes: std::collections::BTreeMap<cshell_domain::ProfileId, TerminalTheme>,
}

const RAPID_RENDERER_FAILURE_WINDOW: std::time::Duration = std::time::Duration::from_secs(5);
const HARDWARE_RECOVERY_FAILURE_THRESHOLD: u8 = 3;

#[derive(Default)]
pub(crate) struct RendererRecoveryState {
    recovering: bool,
    last_ready: Option<std::time::Instant>,
    rapid_failures: u8,
}

impl RendererRecoveryState {
    pub(crate) fn note_ready(&mut self, now: std::time::Instant) {
        self.recovering = false;
        self.last_ready = Some(now);
    }

    pub(crate) fn note_failure(&mut self, now: std::time::Instant) {
        self.recovering = true;
        if self.last_ready.is_some_and(|ready| {
            now.saturating_duration_since(ready) < RAPID_RENDERER_FAILURE_WINDOW
        }) {
            self.rapid_failures = self.rapid_failures.saturating_add(1);
        } else {
            self.rapid_failures = 1;
        }
    }

    pub(crate) fn note_recovery_init_failure(&mut self) {
        self.recovering = true;
        self.rapid_failures = self.rapid_failures.saturating_add(1);
    }

    pub(crate) fn is_recovering(&self) -> bool {
        self.recovering
    }

    pub(crate) fn prefer_software(&self, force_software_recovery: bool) -> bool {
        if !self.recovering {
            return false;
        }
        force_software_recovery || self.rapid_failures >= HARDWARE_RECOVERY_FAILURE_THRESHOLD
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct SessionLocalTarget {
    program: String,
    wsl_distro: Option<String>,
}

struct PendingAmbiguousDrop {
    paths: Vec<std::path::PathBuf>,
}

// Winit reports one DroppedFile per path. Keep the first sample, including
// an unavailable position, until egui consumes the batch on the next frame.
#[derive(Default)]
enum DropPosition {
    #[default]
    Idle,
    Captured(Option<egui::Pos2>),
}

impl DropPosition {
    fn capture(&mut self, cursor: impl FnOnce() -> Option<egui::Pos2>) {
        if matches!(self, Self::Idle) {
            *self = Self::Captured(cursor());
        }
    }

    fn take_for_frame(
        &mut self,
        dropped: bool,
        hovering: bool,
        cursor: impl FnOnce() -> Option<egui::Pos2>,
    ) -> Option<egui::Pos2> {
        match (dropped, std::mem::take(self)) {
            (true, Self::Captured(position)) => position,
            (false, _) if hovering => cursor(),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum DropTargetResolution {
    Pane {
        rect: egui::Rect,
        tab_id: Option<cshell_domain::TabId>,
    },
    OutsidePanes,
    UnknownLocation,
}

fn resolve_trusted_drop_pane(
    drag_pointer: Option<egui::Pos2>,
    panes: &[cshell_ui::WorkspacePaneView],
) -> DropTargetResolution {
    let Some(pos) = drag_pointer else {
        return DropTargetResolution::UnknownLocation;
    };
    panes.iter().find(|pane| pane.rect.contains(pos)).map_or(
        DropTargetResolution::OutsidePanes,
        |pane| DropTargetResolution::Pane {
            rect: pane.rect,
            tab_id: pane.tab_id,
        },
    )
}

#[derive(Default)]
struct SplitRenderFrame {
    viewport: TerminalViewport,
    theme: TerminalTheme,
    terminal: Option<cshell_render::TerminalSurfaceFrame>,
    log: Option<cshell_render::LogSurfaceFrame>,
    decorations: TerminalDecorations,
    log_decorations: LogDecorations,
    focused: bool,
}

#[derive(Default)]
struct CachedTabView {
    reading: terminal_reading::State,
    clipboard: terminal_clipboard::State,
    surface: TerminalSurfaceModel,
    decorations: TerminalDecorations,
    log_surface: Option<LogSurfaceModel>,
    terminal_scrollback: bool,
    log_decorations: LogDecorations,
    query: String,
    options: cshell_render::TerminalSearchOptions,
    search_open: bool,
    last_log_page: Option<(LogSourceId, u64)>,
}

struct TabReflowRequest {
    tab_id: Option<cshell_domain::TabId>,
    request: LogReflowRequest,
}
struct TabReflowResult {
    tab_id: Option<cshell_domain::TabId>,
    result: Result<LogReflowLayout, LogSurfaceError>,
}

struct LogReflowWorker {
    requests: Option<std::sync::mpsc::Sender<TabReflowRequest>>,
    results: std::sync::mpsc::Receiver<TabReflowResult>,
    worker: Option<std::thread::JoinHandle<()>>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum LogScrollbarAction {
    FollowTail,
    JumpTo(u64),
}

#[derive(Debug, Eq, PartialEq)]
enum PasteDecision {
    Immediate(String),
    Confirm(String),
}

struct PendingPaste {
    text: String,
    session_id: SessionId,
    session_title: String,
    local_only: bool,
    target_tab: Option<cshell_domain::TabId>,
}

struct PendingLocalDrop {
    tab: Option<cshell_domain::TabId>,
    dialect: local_drop::LocalShellDialect,
    wsl_distro: Option<String>,
    paths: Vec<std::path::PathBuf>,
    blocked: bool,
}

impl DesktopApp {
    fn schedule_egui_repaint(&mut self, output: &egui::FullOutput, now: std::time::Instant) {
        self.egui_repaint_deadline = output
            .viewport_output
            .get(&egui::ViewportId::ROOT)
            .filter(|viewport| viewport.repaint_delay != std::time::Duration::MAX)
            .and_then(|viewport| now.checked_add(viewport.repaint_delay));
    }

    fn poll_egui_repaint(&mut self, now: std::time::Instant) -> bool {
        if self
            .egui_repaint_deadline
            .is_some_and(|deadline| deadline <= now)
        {
            self.egui_repaint_deadline = None;
            true
        } else {
            false
        }
    }

    fn next_wake_deadline(&self, poll_deadline: std::time::Instant) -> std::time::Instant {
        [self.cursor_blink.next_toggle(), self.egui_repaint_deadline]
            .into_iter()
            .flatten()
            .fold(poll_deadline, std::cmp::min)
    }

    fn terminal_selection_text(
        &self,
    ) -> Option<Result<String, cshell_render::TerminalInteractionError>> {
        if let Some(selection) = &self.terminal_clipboard.all {
            return Some(selection.text());
        }
        if let Some(text) = self.cross_selection_text() {
            return Some(text);
        }
        if let (Some(frame), Some(snapshot), Some(selection)) = (
            &self.terminal_clipboard.history_frame,
            &self.terminal_clipboard.snapshot,
            self.terminal_decorations.selection,
        ) {
            return Some(terminal_clipboard::history_text(frame, snapshot, selection));
        }
        Some(
            self.terminal_decorations.selection?.text(
                self.terminal_clipboard
                    .snapshot
                    .as_ref()
                    .or_else(|| self.terminal_surface.latest_snapshot())?,
            ),
        )
    }

    fn poll_terminal_search(&mut self) -> bool {
        let mut redraw_needed = false;
        let search_response = self
            .terminal_search
            .as_ref()
            .and_then(TerminalSearchWorker::take_latest);
        if let Some(response) = search_response {
            let current_generation = self
                .terminal_clipboard
                .snapshot
                .as_ref()
                .or_else(|| self.terminal_surface.latest_snapshot())
                .map(|snapshot| snapshot.generation);
            if response.revision == self.terminal_search_revision
                && current_generation == Some(response.snapshot_generation)
            {
                match response.result {
                    Ok(result) => {
                        self.terminal_search_error = None;
                        let previous_active =
                            self.terminal_decorations.active_search_match.unwrap_or(0);
                        self.terminal_decorations.search = result;
                        self.terminal_decorations.active_search_match =
                            (!self.terminal_decorations.search.matches.is_empty()).then_some(
                                previous_active
                                    .min(self.terminal_decorations.search.matches.len() - 1),
                            );
                        self.bump_terminal_decorations();
                        redraw_needed = true;
                    }
                    Err(error) => {
                        self.terminal_search_error = Some(error.to_string());
                        self.terminal_decorations.search = Default::default();
                        self.terminal_decorations.active_search_match = None;
                        self.bump_terminal_decorations();
                        redraw_needed = true;
                        tracing::warn!(%error, "terminal search rejected");
                    }
                }
            }
        }
        redraw_needed
    }

    fn poll_primary_terminal(&mut self, now: std::time::Instant) -> bool {
        let mut redraw_needed = false;
        if let Some(view) = self.daemon.as_ref().map(DesktopDaemonConnection::view)
            && self.finish_cancelled_launch(&view)
        {
            return true;
        }
        if let Some(daemon) = &self.daemon
            && (self.current_workspace_tab.is_none()
                || self
                    .current_workspace_tab
                    .and_then(|tab| self.workspace.sessions.get(&tab))
                    .is_some_and(|id| daemon.view().session_id == Some(*id)))
        {
            let view = daemon.view();
            if self.log_surface.is_some()
                && self.submitted_log_page.is_none()
                && view.session_id.is_some()
            {
                let request = if self.terminal_scrollback {
                    self.initial_terminal_history_request()
                } else {
                    cshell_render::LogPageRequest {
                        source_id: cshell_render::LogSourceId(0),
                        follow_tail: true,
                        anchor_line_id: 0,
                        cell_offset: 0,
                        rows_before: self.viewport_rows.saturating_add(128).min(4095),
                        rows_after: 0,
                    }
                };
                if self.terminal_scrollback {
                    daemon.request_terminal_history_page(request);
                } else {
                    daemon.request_log_page(request);
                }
            }
            redraw_needed |= self
                .profile_panel
                .set_launch_error(view.launch_error.clone(), view.session_profile_id);
            if let Some(response) = view.history_search.as_ref()
                && self
                    .submitted_history_search
                    .as_ref()
                    .is_none_or(|submitted| !Arc::ptr_eq(submitted, response))
            {
                self.submitted_history_search = Some(Arc::clone(response));
                if response.revision == self.terminal_search_revision
                    && self.log_surface.is_some()
                    && self.terminal_search_open
                    && self.history_search_direction.is_some()
                {
                    if let Some(matched) = response.result.matches.first() {
                        self.terminal_search_error = response.result.incomplete.then(|| {
                            "history search encountered a truncated oversized line".to_owned()
                        });
                        self.log_decorations.revision =
                            self.log_decorations.revision.wrapping_add(1);
                        self.log_decorations.active_search_match = Some(LogSearchMatch {
                            line_id: matched.line_id,
                            byte_range: matched.byte_start..matched.byte_end,
                        });
                        if let Some(surface) = &mut self.log_surface {
                            surface.jump_to_byte(matched.line_id, matched.byte_start);
                        }
                        self.history_search_direction = None;
                        redraw_needed = true;
                    } else if let (Some(line_id), Some(byte_offset), Some(direction)) = (
                        response.result.next_line_id,
                        response.result.next_byte_offset,
                        self.history_search_direction,
                    ) {
                        daemon.request_history_search(self.history_search_request(
                            response.revision,
                            direction,
                            Some((line_id, byte_offset)),
                        ));
                    } else {
                        self.terminal_search_error = Some(if response.result.incomplete {
                            "history search is incomplete because a logical line exceeded 4 MiB"
                                .to_owned()
                        } else {
                            "no history match found".to_owned()
                        });
                        redraw_needed = true;
                    }
                }
            }
            redraw_needed |= self.view_model.daemon_connected != view.connected;
            redraw_needed |= self.view_model.daemon_status_detail != view.detail;
            redraw_needed |= self.view_model.terminal_generation
                != view.snapshot.as_ref().map(|snapshot| snapshot.generation);
            self.view_model.daemon_connected = view.connected;
            let can_reconnect =
                view.session_profile_id.is_some() && !view.connected && !view.session_opening;
            redraw_needed |= self.view_model.can_reconnect_ssh != can_reconnect;
            self.view_model.can_reconnect_ssh = can_reconnect;
            self.view_model.daemon_status_detail = view.detail;
            self.view_model.terminal_generation =
                view.snapshot.as_ref().map(|snapshot| snapshot.generation);
            if let Some(snapshot) = view.snapshot {
                if self.log_surface.is_none() {
                    redraw_needed |= self.cursor_blink.synchronize(
                        Some(snapshot.as_ref()),
                        self.window_active && view.connected,
                        now,
                    );
                }
                redraw_needed |= self.terminal_surface.submit_snapshot(snapshot);
            }
            if let Some(page) = view.log_page
                && view.log_page_terminal_history == self.terminal_scrollback
            {
                let key = (page.source_id, page.revision);
                if self.submitted_log_page != Some(key)
                    && let Some(log_surface) = &mut self.log_surface
                {
                    redraw_needed = true;
                    if let Err(error) = log_surface.submit_page(page) {
                        tracing::error!(%error, "daemon log page rejected by render model");
                    }
                    // A delivered page is immutable. Even when it is stale for
                    // the current anchor, retrying it every frame cannot make it
                    // acceptable and would only flood the log until the newer
                    // request arrives on the dedicated paging connection.
                    self.submitted_log_page = Some(key);
                }
            }
            if view.session_id.is_none() && !view.connected && !view.session_opening {
                redraw_needed |= self.view_model.selected.is_some();
                if self.view_model.selected.is_some() {
                    self.terminal_surface = TerminalSurfaceModel::default();
                    self.terminal_decorations = TerminalDecorations::default();
                    self.terminal_clipboard = terminal_clipboard::State::default();
                    self.log_surface = None;
                    self.terminal_scrollback = false;
                    self.submitted_log_page = None;
                }
                self.view_model.selected = None;
                for entry in &mut self.view_model.sessions {
                    entry.connected = false;
                }
            }
            if let Some(session_id) = view.session_id {
                if self.pending_tab == Some(session_id) || view.launch_error.is_some() {
                    self.pending_tab = None;
                }
                if self.pending_tab.is_none() && self.view_model.selected != Some(session_id) {
                    self.terminal_surface = TerminalSurfaceModel::default();
                    self.terminal_decorations = TerminalDecorations::default();
                    self.terminal_clipboard = terminal_clipboard::State::default();
                    self.log_surface = None;
                    self.terminal_scrollback = false;
                    self.submitted_log_page = None;
                    self.view_model.selected = Some(session_id);
                    redraw_needed = true;
                }
                for entry in &mut self.view_model.sessions {
                    let connected = entry.id == session_id && view.connected;
                    redraw_needed |= entry.connected != connected;
                    entry.connected = connected;
                }
                if let Some(session) = self
                    .view_model
                    .sessions
                    .iter_mut()
                    .find(|session| session.id == session_id)
                {
                    redraw_needed |= session.connected != view.connected;
                    session.connected = view.connected;
                } else {
                    redraw_needed = true;
                    self.view_model
                        .sessions
                        .push(cshell_ui::SessionTabViewModel {
                            id: session_id,
                            title: view
                                .session_title
                                .clone()
                                .unwrap_or_else(|| "Terminal".to_owned()),
                            connected: view.connected,
                        });
                    self.view_model.selected = Some(session_id);
                }
            }
        }
        if let Some(view) = self.daemon.as_ref().map(DesktopDaemonConnection::view) {
            redraw_needed |= self.sync_opened_sessions(&view);
        }
        redraw_needed
    }

    fn sync_opened_sessions(&mut self, view: &daemon_connection::DesktopDaemonView) -> bool {
        // Runtime-only scope shared by this GUI's windows. A daemon listing is
        // metadata, not evidence that this application run opened those sessions.
        let mut opened = self
            .opened_sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        opened.extend(self.workspace.sessions.values().copied());
        if let Some(id) = view.session_id {
            opened.insert(id);
        }
        if let Some(id) = view.closed_session {
            opened.remove(&id);
        }
        let mut sessions: Vec<_> = if let Some(summaries) = &view.sessions {
            summaries
                .iter()
                .filter_map(|summary| {
                    let id = SessionId::from_bytes(summary.session_id.as_slice().try_into().ok()?);
                    opened
                        .contains(&id)
                        .then(|| cshell_ui::SessionTabViewModel {
                            id,
                            title: summary.title.clone(),
                            connected: view.connected && view.session_id == Some(id),
                        })
                })
                .collect()
        } else {
            self.view_model
                .sessions
                .iter()
                .filter(|entry| opened.contains(&entry.id))
                .cloned()
                .collect()
        };
        if let Some(id) = view.session_id
            && opened.contains(&id)
            && !sessions.iter().any(|session| session.id == id)
        {
            sessions.push(cshell_ui::SessionTabViewModel {
                id,
                title: view
                    .session_title
                    .clone()
                    .unwrap_or_else(|| "Terminal".into()),
                connected: view.connected,
            });
        }
        let reusable = view
            .sessions
            .as_ref()
            .map(|all| {
                all.iter()
                    .filter(|s| s.can_duplicate_ssh_channel && s.running)
                    .filter_map(|s| {
                        Some(SessionId::from_bytes(
                            s.session_id.as_slice().try_into().ok()?,
                        ))
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let targets: std::collections::BTreeMap<_, _> = view
            .sessions
            .iter()
            .flatten()
            .filter_map(|summary| {
                let id = SessionId::from_bytes(summary.session_id.as_slice().try_into().ok()?);
                opened
                    .contains(&id)
                    .then_some((id, summary.ssh_target.as_ref()?.clone()))
            })
            .collect();
        let mut daemon_local_targets: Vec<(SessionId, SessionLocalTarget)> = view
            .sessions
            .iter()
            .flatten()
            .filter_map(|summary| {
                let id = SessionId::from_bytes(summary.session_id.as_slice().try_into().ok()?);
                let target = summary.local_target.as_ref()?;
                (opened.contains(&id) && !target.program.trim().is_empty()).then(|| {
                    (
                        id,
                        SessionLocalTarget {
                            program: target.program.clone(),
                            wsl_distro: target.wsl_distro.clone(),
                        },
                    )
                })
            })
            .collect();
        if let (Some(id), Some(target)) = (view.session_id, view.session_local_target.as_ref())
            && opened.contains(&id)
            && !target.program.trim().is_empty()
        {
            daemon_local_targets.push((
                id,
                SessionLocalTarget {
                    program: target.program.clone(),
                    wsl_distro: target.wsl_distro.clone(),
                },
            ));
        }
        let changed = self.view_model.sessions != sessions
            || self.view_model.reusable_ssh_sessions != reusable
            || self.ssh_targets != targets;
        drop(opened);
        for (id, target) in daemon_local_targets {
            self.session_local_programs.insert(id, target);
        }
        if self.ssh_targets != targets {
            self.ssh_targets = targets;
            self.refresh_ssh_route_labels();
        }
        self.view_model.reusable_ssh_sessions = reusable;
        self.view_model.sessions = sessions;
        changed
    }

    fn update_profile_themes(&mut self, view: &profile_connection::DesktopProfileView) -> bool {
        let policies = self.terminal_policy_panel.catalog();
        let stamp = policies
            .as_ref()
            .map(|p| (p.catalog.revision, p.profile_revision, p.host_revision));
        if self.profile_theme_generation == Some(view.generation)
            && self.profile_policy_stamp == stamp
        {
            return false;
        }
        self.profile_theme_generation = Some(view.generation);
        self.profile_policy_stamp = stamp;
        self.profile_themes.clear();
        self.default_terminal_theme = TerminalTheme::Dark;
        if let Some(data) = &view.catalog {
            self.default_terminal_theme =
                TerminalTheme::from_catalog_name(&data.defaults.theme, &data.themes);
            let snapshot = cshell_application::CatalogSnapshot {
                revision: data.revision,
                defaults: data.defaults.clone(),
                folders: data.folders.clone(),
                profiles: data.profiles.clone(),
                ssh_connections: data.ssh_connections.clone(),
                local_connections: data.local_connections.clone(),
                themes: data.themes.clone(),
            };
            if let Ok(catalog) = cshell_application::ProfileCatalog::from_snapshot(snapshot) {
                for profile in &data.profiles {
                    let settings = policies
                        .as_ref()
                        .filter(|p| p.profile_revision == data.revision)
                        .and_then(|p| {
                            cshell_application::resolve_validated_terminal_context(
                                &catalog,
                                &p.catalog,
                                &cshell_application::TerminalResolutionContext {
                                    profile_id: profile.id,
                                    host_id: None,
                                    temporary: Default::default(),
                                },
                                None,
                            )
                            .ok()
                            .map(|(settings, _)| settings)
                        })
                        .or_else(|| catalog.resolve(profile.id).ok());
                    if let Some(settings) = settings {
                        self.profile_themes.insert(
                            profile.id,
                            TerminalTheme::from_catalog_name(&settings.theme.value, &data.themes),
                        );
                    }
                }
            }
        }
        true
    }

    fn theme_for_tab(&self, tab: Option<cshell_domain::TabId>) -> TerminalTheme {
        if let Some(tab) = tab
            && let Some(session) = self.workspace.sessions.get(&tab)
            && let Some(profile) = self
                .workspace
                .document
                .bindings
                .iter()
                .find(|b| b.tab_id == tab)
                .and_then(|b| b.profile_id)
            && let Some(profiles) = self.profiles.as_ref().and_then(|p| p.view().catalog)
            && let Some(theme) =
                self.terminal_policy_panel
                    .theme_for(tab, *session, profile, profiles.revision)
        {
            return TerminalTheme::from_catalog_name(&theme, &profiles.themes);
        }
        tab.and_then(|tab| {
            self.workspace
                .document
                .bindings
                .iter()
                .find(|b| b.tab_id == tab)
        })
        .and_then(|binding| binding.profile_id)
        .and_then(|id| self.profile_themes.get(&id).copied())
        .unwrap_or(self.default_terminal_theme)
    }

    fn prepare_split_frames(&mut self, scale: f32) -> Option<Vec<SplitRenderFrame>> {
        if self.view_model.pane_views.len() < 2 {
            return None;
        }
        let renderer = self.renderer.as_ref()?;
        let mut frames = Vec::new();
        for pane in &self.view_model.pane_views {
            let theme = self.theme_for_tab(pane.tab_id);
            let viewport = TerminalViewport::from_logical_rect(pane.rect, scale);
            let rows = renderer.viewport_rows(viewport);
            let columns = renderer.viewport_columns(viewport);
            let focused = pane.tab_id == self.current_workspace_tab && pane.tab_id.is_some();
            let cached = pane
                .tab_id
                .and_then(|tab| self.cached_tab_views.get_mut(&tab));
            let frozen_snapshot = if focused {
                self.terminal_clipboard.snapshot.clone()
            } else {
                cached.as_ref().and_then(|c| c.clipboard.snapshot.clone())
            };
            let frozen_history = if focused {
                self.terminal_clipboard.history_frame.clone()
            } else {
                cached
                    .as_ref()
                    .and_then(|c| c.clipboard.history_frame.clone())
            };
            let memory_history = if focused {
                self.terminal_scrollback
            } else {
                cached.as_ref().is_some_and(|c| c.terminal_scrollback)
            };
            let (surface, log_surface, decorations, log_decorations) = if focused {
                (
                    &mut self.terminal_surface,
                    &mut self.log_surface,
                    &mut self.terminal_decorations,
                    &mut self.log_decorations,
                )
            } else if let Some(cached) = cached {
                (
                    &mut cached.surface,
                    &mut cached.log_surface,
                    &mut cached.decorations,
                    &mut cached.log_decorations,
                )
            } else {
                frames.push(SplitRenderFrame {
                    viewport,
                    theme,
                    ..Default::default()
                });
                continue;
            };
            let connection = if focused {
                self.daemon.as_ref()
            } else {
                pane.tab_id.and_then(|t| self.pane_daemons.get(&t))
            };
            let mut frame = SplitRenderFrame {
                viewport,
                theme,
                focused,
                ..Default::default()
            };
            if let Some(log_surface) = log_surface {
                if let Some(request) = log_surface.request_reflow(columns)
                    && self
                        .log_reflow
                        .as_ref()
                        .is_none_or(|w| !w.submit(request, pane.tab_id))
                {
                    log_surface.reflow_failed();
                }
                if let Some(request) = log_surface.take_page_request(rows)
                    && let Some(connection) = connection
                {
                    if memory_history {
                        connection.request_terminal_history_page(request);
                    } else {
                        connection.request_log_page(request);
                    }
                }
                frame.log = frozen_history.or_else(|| log_surface.prepare_frame(rows));
            } else {
                if let Some(connection) = connection {
                    connection.request_resize(
                        rows,
                        columns,
                        viewport.width.min(u32::from(u16::MAX)) as u16,
                        viewport.height.min(u32::from(u16::MAX)) as u16,
                    );
                }
                frame.terminal = surface.prepare_frame(0, rows);
                if let (Some(terminal), Some(snapshot)) = (&mut frame.terminal, &frozen_snapshot) {
                    terminal.snapshot = snapshot.clone();
                    terminal.plan.generation = snapshot.generation;
                }
            }
            if let Some(session) = pane
                .tab_id
                .and_then(|tab| self.workspace.sessions.get(&tab).copied())
                && let Some(worker) = &mut self.highlight_worker
            {
                let profile = connection.and_then(|c| c.session_profile(session));
                let (revision, rules) = self.terminal_tools_panel.highlight_rules(session, profile);
                if let Some(terminal) = &frame.terminal {
                    worker.terminal(
                        session,
                        revision,
                        rules,
                        terminal.snapshot.clone(),
                        decorations,
                    );
                } else if let Some(log) = &frame.log {
                    worker.log(session, revision, rules, log, log_decorations);
                }
            }
            frame.decorations = decorations.clone();
            frame.log_decorations = log_decorations.clone();
            frames.push(frame);
        }
        Some(frames)
    }

    fn refresh_workspace_tabs(&mut self) {
        self.update_workspace_tab_models();
        if self.workspace.writable
            && !self.secondary_window
            && let Some(connection) = &self.workspace_connection
        {
            connection.save(&self.workspace.document);
        }
    }

    fn update_workspace_tab_models(&mut self) {
        self.refresh_ssh_route_labels();
        self.view_model.workspace_document = Some(self.workspace.document.clone());
        self.view_model.workspace_window_id = Some(self.workspace.window_id);
        let focused = self.workspace.focused_group();
        self.view_model.tabs = self
            .workspace
            .document
            .tab_groups
            .iter()
            .find(|g| g.id == focused)
            .unwrap_or(&self.workspace.document.tab_groups[0])
            .tabs
            .iter()
            .filter_map(|id| {
                let binding = self
                    .workspace
                    .document
                    .bindings
                    .iter()
                    .find(|b| b.tab_id == *id)?;
                Some(cshell_ui::WorkspaceTabViewModel {
                    id: *id,
                    title: binding.title.clone(),
                    session_id: self.workspace.sessions.get(id).copied(),
                })
            })
            .collect();
        self.view_model.selected_tab = self.workspace.active();
    }

    fn refresh_ssh_route_labels(&mut self) {
        self.view_model.ssh_routes = self
            .workspace
            .sessions
            .iter()
            .filter_map(|(tab, session)| {
                let route = &self.ssh_targets.get(session)?.route;
                (!route.is_empty()).then(|| (*tab, route.join(" → ")))
            })
            .collect();
    }

    fn ssh_route_for_tab(&self, session: SessionId) -> Option<&str> {
        let tab = self.current_workspace_tab?;
        if self.workspace.sessions.get(&tab) != Some(&session) {
            return None;
        }
        self.view_model.ssh_routes.get(&tab).map(String::as_str)
    }

    fn initialize_workspace(&mut self, view: &workspace_connection::WorkspaceView) {
        // Reading the saved revision remains the autosave/CAS barrier. Startup
        // opens a fresh window, never stale placeholders or automatic terminals.
        // Preserve the saved snapshot until the user edits the new workspace.
        self.workspace = workspace_model::DesktopWorkspace {
            writable: view.error.is_none() && !view.paused && !view.blocked,
            ..Default::default()
        };
        self.workspace_layout_error = view.error.clone();
        self.workspace_loaded = true;
        self.current_workspace_tab = None;
        self.view_model.selected = None;
        if let Some(config) = self.workspace_config.take() {
            self.daemon_config = Some(config.clone());
            self.daemon = match DesktopDaemonConnection::start_idle(config) {
                Ok(daemon) => Some(daemon),
                Err(error) => {
                    self.view_model.workspace_status = error.to_string();
                    None
                }
            };
        }
        self.update_workspace_tab_models();
    }

    fn switch_tab_view(&mut self, tab: cshell_domain::TabId) {
        if self.current_workspace_tab == Some(tab) {
            return;
        }
        self.release_remote_mouse();
        self.terminal_click = TerminalClickState::default();
        if self.terminal_clipboard.all.is_some() {
            self.clear_clipboard_selection();
        }
        if self.window_active
            && let Some(sync) = &self.sync_input
        {
            sync.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .source_changed(tab);
        }
        if let Some(window) = &self.window {
            terminal_ime::disable(window, self.egui_state.as_mut());
            self.terminal_ime.cancel();
        }
        if let Some(previous) = self.current_workspace_tab {
            if let Some(connection) = self.daemon.take() {
                self.pane_daemons.insert(previous, connection);
            }
            self.daemon = self
                .pane_daemons
                .remove(&tab)
                .or_else(|| self.sync_daemons.remove(&tab));
        } else if let Some(connection) = self.pane_daemons.remove(&tab) {
            if let Some(idle) = self.daemon.take() {
                self.retire_or_keep_closing_daemon(idle);
            }
            self.daemon = Some(connection);
        }
        if self.daemon.is_none()
            && let Some(config) = &self.daemon_config
        {
            self.daemon = DesktopDaemonConnection::start_idle(config.clone()).ok();
        }
        self.terminal_clipboard.menu = None;
        let old = CachedTabView {
            reading: std::mem::take(&mut self.terminal_reading),
            clipboard: std::mem::take(&mut self.terminal_clipboard),
            surface: std::mem::take(&mut self.terminal_surface),
            decorations: std::mem::take(&mut self.terminal_decorations),
            log_surface: self.log_surface.take(),
            terminal_scrollback: self.terminal_scrollback,
            log_decorations: std::mem::take(&mut self.log_decorations),
            query: std::mem::take(&mut self.terminal_search_query),
            options: std::mem::take(&mut self.terminal_search_options),
            search_open: self.terminal_search_open,
            last_log_page: self.submitted_log_page,
        };
        if let Some(id) = self.current_workspace_tab {
            self.cached_tab_views.insert(id, old);
        }
        let next = self.cached_tab_views.remove(&tab).unwrap_or_default();
        self.terminal_reading = next.reading;
        self.terminal_surface = next.surface;
        self.terminal_decorations = next.decorations;
        self.terminal_clipboard = next.clipboard;
        self.log_surface = next.log_surface;
        self.terminal_scrollback = next.terminal_scrollback;
        self.log_decorations = next.log_decorations;
        self.terminal_search_query = next.query;
        self.terminal_search_options = next.options;
        self.terminal_search_open = next.search_open;
        self.terminal_search_revision = self.terminal_search_revision.saturating_add(1);
        self.terminal_search_requested_generation = None;
        self.submitted_log_page = next.last_log_page;
        self.submitted_history_search = None;
        self.history_search_direction = None;
        self.terminal_search_focus_requested = false;
        self.terminal_search_error = None;
        self.pending_paste = None;
        self.terminal_selecting = false;
        self.terminal_clipboard.menu = None;
        self.wheel_row_accumulator = 0.0;
        self.current_workspace_tab = Some(tab);
        self.view_model.unread_output_tabs.remove(&tab);
    }

    fn activate_workspace_tab(&mut self, tab: cshell_domain::TabId) {
        let _ = self.sync_termination();
        let _ = self.poll_closing_workspace_tab();
        if self
            .workspace_connection
            .as_ref()
            .is_some_and(|c| c.view().paused)
        {
            return;
        }
        if self.workspace.pending_launch.is_some() {
            self.view_model.selected_tab = self.workspace.active();
            return;
        }
        if self.workspace.window_of_tab(tab) != Some(self.workspace.window_id) {
            return;
        }
        self.switch_tab_view(tab);
        self.workspace.select(tab);
        self.resume_workspace_tab_runtime(tab);
        self.refresh_workspace_tabs();
    }

    /// Restore an existing runtime view without modifying the saved layout.
    /// Process-close recovery must also work while autosave is paused.
    fn resume_workspace_tab_runtime(&mut self, tab: cshell_domain::TabId) {
        let _ = self.sync_termination();
        let _ = self.poll_closing_workspace_tab();
        if self.workspace.window_of_tab(tab) != Some(self.workspace.window_id) {
            return;
        }
        self.switch_tab_view(tab);
        self.view_model.selected = self.workspace.sessions.get(&tab).copied();
        if let Some(daemon) = &self.daemon {
            if self.is_active_close_connection(daemon.id())
                || self
                    .closing_workspace_tab
                    .is_some_and(|pending| pending.tab == tab)
            {
                self.pending_tab = None;
                return;
            }
            if let Some(id) = self.view_model.selected {
                if daemon.view().session_id != Some(id) {
                    self.pending_tab = Some(id);
                    daemon.attach_session(id);
                } else {
                    self.pending_tab = None;
                }
            } else {
                self.pending_tab = None;
                daemon.detach_for_placeholder();
            }
        }
    }

    fn prepare_profile_tab(&mut self, id: cshell_domain::ProfileId) -> bool {
        if self.workspace.pending_launch.is_some()
            || self.closing_workspace_tab.is_some()
            || !self.pending_close_tabs.is_empty()
            || self
                .workspace_connection
                .as_ref()
                .is_some_and(|c| c.view().paused)
            || (!self.workspace_loaded && self.workspace_connection.is_some())
        {
            return false;
        }
        if let Some(tab) = self.current_workspace_tab
            && self.workspace.group_of_tab(tab) == Some(self.workspace.focused_group())
            && !self.workspace.sessions.contains_key(&tab)
            && self
                .workspace
                .document
                .bindings
                .iter()
                .any(|binding| binding.tab_id == tab && binding.profile_id == Some(id))
            && self.daemon.as_ref().is_some_and(|daemon| {
                let view = daemon.view();
                view.session_profile_id == Some(id) && view.launch_error.is_some()
            })
        {
            self.pending_launch_local_program = self
                .saved_local_target_for_profile(id)
                .map(|target| (tab, target));
            self.workspace.pending_launch = Some(tab);
            return true;
        }
        self.pending_terminal_context = None;
        self.pending_preferred_local_shell = None;
        self.pending_launch_local_program = None;
        let title = self
            .profiles
            .as_ref()
            .and_then(|p| p.view().catalog)
            .and_then(|catalog| catalog.profiles.into_iter().find(|p| p.id == id))
            .map_or("Profile".into(), |p| p.name);
        let Some(tab) = self.workspace.add(Some(id), title) else {
            self.view_model.workspace_status = "Workspace tab limit reached".into();
            return false;
        };
        self.switch_tab_view(tab);
        self.pending_launch_local_program = self
            .saved_local_target_for_profile(id)
            .map(|target| (tab, target));
        self.workspace.pending_launch = Some(tab);
        self.view_model.selected = None;
        self.refresh_workspace_tabs();
        true
    }

    fn apply_log_reflow(&mut self, completed: TabReflowResult) -> bool {
        let active = completed.tab_id == self.current_workspace_tab;
        let surface = if active {
            self.log_surface.as_mut()
        } else {
            completed
                .tab_id
                .and_then(|tab| self.cached_tab_views.get_mut(&tab))
                .and_then(|v| v.log_surface.as_mut())
        };
        let Some(surface) = surface else {
            return false;
        };
        match completed.result {
            Ok(layout) => {
                let promoted = surface.submit_reflow(layout);
                let reached_tail =
                    promoted && matches!(surface.mode(), cshell_render::ScrollMode::FollowTail);
                if reached_tail {
                    self.finish_async_history_scroll(completed.tab_id);
                }
                if let Some(e2e) = &mut self.window_e2e {
                    e2e.note_reflow(promoted);
                }
                promoted
                    && (active
                        || completed
                            .tab_id
                            .is_some_and(|tab| self.workspace.visible_tabs().contains(&tab)))
            }
            Err(error) => {
                surface.reflow_failed();
                tracing::error!(%error, "background log reflow failed");
                false
            }
        }
    }

    fn discard_closed_tab_view(&mut self, tab: cshell_domain::TabId) {
        self.ssh_tab_states
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&tab);
        self.cached_tab_views.remove(&tab);
        if let Some(connection) = self.pane_daemons.remove(&tab) {
            self.retire_or_keep_closing_daemon(connection);
        }
        if self.current_workspace_tab == Some(tab) {
            self.current_workspace_tab = None;
            if let Some(connection) = self.daemon.take() {
                self.retire_or_keep_closing_daemon(connection);
            }
            self.terminal_surface = Default::default();
            self.terminal_decorations = Default::default();
            self.terminal_clipboard = terminal_clipboard::State::default();
            self.log_surface = None;
            self.terminal_scrollback = false;
            self.log_decorations = Default::default();
            self.terminal_search_query.clear();
            self.terminal_search_open = false;
            self.terminal_search_revision = self.terminal_search_revision.saturating_add(1);
            self.pending_paste = None;
            self.view_model.selected = None;
            self.view_model.daemon_connected = false;
            self.view_model.can_reconnect_ssh = false;
        }
    }

    fn ensure_metadata_connection(&mut self) {
        if self.daemon.is_none()
            && let Some(config) = &self.daemon_config
        {
            match DesktopDaemonConnection::start_idle(config.clone()) {
                Ok(connection) => self.daemon = Some(connection),
                Err(error) => self.view_model.input_warning = Some(error.to_string()),
            }
        }
    }

    fn request_termination(&mut self, id: SessionId) {
        self.ensure_metadata_connection();
        if self.view_model.terminate_pending
            || self.closing_workspace_tab.is_some()
            || !self.pending_close_tabs.is_empty()
        {
            self.view_model.terminate_error =
                Some("另一个关闭或终止操作仍在进行，请等待完成后重试。".to_owned());
            return;
        }
        let observed = self
            .view_model
            .sessions
            .iter()
            .any(|session| session.id == id)
            || self
                .workspace
                .sessions
                .values()
                .any(|session| *session == id);
        let mut connection_id = None;
        let error = if self.workspace.pending_launch.is_some() {
            Some("当前连接操作尚未完成，请等待后重试。".to_owned())
        } else if let Some(daemon) = &self.daemon {
            if observed && daemon.terminate_observed_session(id) {
                connection_id = Some(daemon.id());
                None
            } else {
                Some(
                    "未能提交终止请求：会话列表已变化或另一个关闭操作仍在进行，请核对后重试。"
                        .to_owned(),
                )
            }
        } else {
            Some("后台服务尚未连接，未提交终止请求。".to_owned())
        };
        self.view_model.terminate_pending = error.is_none();
        self.view_model.terminate_error = error;
        self.terminate_connection_id = connection_id;
        if self.view_model.terminate_pending
            && let Some(connection_id) = connection_id
        {
            self.closing_workspace_tab = self
                .workspace
                .sessions
                .iter()
                .find(|(tab, session)| {
                    **session == id
                        && self.workspace.window_of_tab(**tab) == Some(self.workspace.window_id)
                })
                .map(|(tab, _)| PendingWorkspaceTabClose {
                    tab: *tab,
                    session: id,
                    connection_id,
                });
            self.pending_paste = None;
        }
    }

    fn sync_termination(&mut self) -> bool {
        if !self.view_model.terminate_pending {
            return false;
        }
        let tracked_id = self.terminate_connection_id;
        let Some(view) = tracked_id
            .and_then(|id| self.daemon_view_by_id(id))
            .or_else(|| self.daemon.as_ref().map(DesktopDaemonConnection::view))
        else {
            self.view_model.terminate_pending = false;
            self.view_model.terminate_error = Some("终止会话的连接已断开，请重试。".into());
            self.terminate_connection_id = None;
            if let Some(id) = tracked_id
                && self
                    .closing_workspace_tab
                    .is_some_and(|pending| pending.connection_id == id)
            {
                self.closing_workspace_tab = None;
            }
            return true;
        };
        if view.closed_session == self.view_model.terminate_target
            && let Some(closed) = view.closed_session
        {
            self.forget_closed_session(closed);
            self.view_model.terminate_pending = false;
            self.view_model.confirm_terminate = false;
            self.view_model.terminate_target = None;
            self.view_model.terminate_error = None;
            self.terminate_connection_id = None;
            if let Some(id) = tracked_id
                && self.closing_workspace_tab.is_none()
            {
                self.finish_closing_connection(id);
            }
            true
        } else if view.close_pending.is_none()
            && let Some(error) = &view.close_error
        {
            self.view_model.terminate_pending = false;
            self.view_model.terminate_error = Some(error.clone());
            self.terminate_connection_id = None;
            if let Some(id) = tracked_id {
                if self
                    .closing_workspace_tab
                    .is_some_and(|pending| pending.connection_id == id)
                {
                    self.closing_workspace_tab = None;
                }
                self.finish_closing_connection(id);
            } else {
                self.closing_workspace_tab = None;
            }
            true
        } else {
            false
        }
    }

    fn direct_local_shell_supported(&self) -> bool {
        self.view_model.discovered_local_shell_supported != Some(false)
    }

    fn sync_daemon_local_shell_capability(
        &mut self,
        view: &daemon_connection::DesktopDaemonView,
    ) -> bool {
        if !view.protocol_negotiated {
            return false;
        }
        let supported = Some(view.discovered_local_shell_supported);
        let changed = self.view_model.discovered_local_shell_supported != supported;
        self.view_model.discovered_local_shell_supported = supported;
        changed
    }

    fn commit_pending_preferred_local_shell(
        &mut self,
        tab: cshell_domain::TabId,
        profile: Option<cshell_domain::ProfileId>,
    ) -> bool {
        let Some((pending_tab, program)) = self.pending_preferred_local_shell.take() else {
            return false;
        };
        if pending_tab == tab && profile.is_none() {
            self.view_model.preferred_local_shell = Some(program.clone());
            self.profile_panel.set_preferred_local_shell(Some(program));
            true
        } else {
            false
        }
    }

    fn default_local_shell_program(&self) -> Option<String> {
        self.view_model
            .local_shells
            .first()
            .map(|shell| shell.program.clone())
    }

    fn infer_local_program_from_title(&self, title: &str) -> Option<String> {
        let trimmed = title.trim();
        if trimmed.is_empty() {
            return None;
        }
        if let Some(shell) = self
            .view_model
            .local_shells
            .iter()
            .find(|shell| shell.name.eq_ignore_ascii_case(trimmed))
        {
            return Some(shell.program.clone());
        }
        let lower = trimmed.to_ascii_lowercase();
        if lower.contains("powershell") || lower.contains("pwsh") {
            Some("pwsh.exe".to_owned())
        } else if lower == "wsl" || lower.contains("wsl") {
            Some("wsl.exe".to_owned())
        } else if lower.contains("command prompt") || lower == "cmd" || lower.contains("cmd.exe") {
            Some("cmd.exe".to_owned())
        } else if lower.contains("git bash") || lower == "bash" || lower.contains("bash.exe") {
            Some(if cfg!(windows) {
                "bash.exe".to_owned()
            } else {
                "/bin/bash".to_owned()
            })
        } else {
            None
        }
    }

    fn saved_local_target_for_profile(
        &self,
        profile_id: cshell_domain::ProfileId,
    ) -> Option<SessionLocalTarget> {
        let connection = self
            .profiles
            .as_ref()?
            .view()
            .catalog?
            .local_connections
            .into_iter()
            .find(|connection| connection.profile_id == profile_id)?;
        let program = if !connection.program.trim().is_empty() {
            connection.program
        } else {
            self.default_local_shell_program()?
        };
        let wsl_distro = local_drop::extract_wsl_distro_from_args(&connection.args);
        Some(SessionLocalTarget {
            program,
            wsl_distro,
        })
    }

    fn record_observed_local_session_program(
        &mut self,
        tab: cshell_domain::TabId,
        session: SessionId,
        profile: Option<cshell_domain::ProfileId>,
        title: &str,
        daemon_local_target: Option<&cshell_ipc::SessionLocalTarget>,
    ) {
        let pending = self
            .pending_launch_local_program
            .take()
            .and_then(|(pending_tab, target)| (pending_tab == tab).then_some(target));
        if let Some(target) = daemon_local_target.filter(|target| !target.program.trim().is_empty())
        {
            self.session_local_programs.insert(
                session,
                SessionLocalTarget {
                    program: target.program.clone(),
                    wsl_distro: target.wsl_distro.clone(),
                },
            );
            return;
        }
        if self.session_local_programs.contains_key(&session) {
            return;
        }
        if profile.is_some() {
            // Only trust the launch-time snapshot captured by this desktop run or
            // daemon launch metadata. Never fall back to reading the mutable saved
            // Profile on reattach, as it may have been edited after process launch.
            if let Some(target) = pending {
                self.session_local_programs.insert(session, target);
            }
            return;
        }
        let binding_program = self
            .workspace
            .document
            .bindings
            .iter()
            .find(|binding| binding.tab_id == tab)
            .and_then(|binding| binding.local_program.clone());
        if let Some(target) = pending.or_else(|| {
            binding_program
                .or_else(|| self.infer_local_program_from_title(title))
                .or_else(|| self.default_local_shell_program())
                .map(|program| SessionLocalTarget {
                    program,
                    wsl_distro: None,
                })
        }) {
            self.session_local_programs.insert(session, target);
        }
    }

    fn clear_failed_pending_launch(&mut self, view: &daemon_connection::DesktopDaemonView) -> bool {
        let mut changed = false;
        if !view.session_opening && !view.connected && self.workspace.pending_launch.is_some() {
            if view.session_profile_id.is_none()
                && let Some(error) = &view.launch_error
            {
                self.view_model.input_warning = Some(error.clone());
                changed = true;
            }
            self.workspace.pending_launch = None;
            self.pending_terminal_context = None;
            self.pending_preferred_local_shell = None;
            self.pending_launch_local_program = None;
        }
        changed
    }

    fn open_local_shell_index(&mut self, index: usize) -> bool {
        if !self.direct_local_shell_supported() {
            self.view_model.input_warning = Some(
                "当前后台服务版本不支持直接选择终端类型，请重启后台服务后重试，或点击「默认本地终端」直接打开。"
                    .into(),
            );
            return true;
        }
        let Some(shell) = self.view_model.local_shells.get(index).cloned() else {
            return false;
        };
        if !self.workspace_loaded
            || self.workspace.pending_launch.is_some()
            || self.closing_workspace_tab.is_some()
            || !self.pending_close_tabs.is_empty()
        {
            return false;
        }
        let Some(tab) = self
            .workspace
            .add_local_shell(Some(shell.program.clone()), shell.name)
        else {
            return false;
        };
        self.switch_tab_view(tab);
        self.view_model.selected = None;
        self.workspace.pending_launch = Some(tab);
        self.pending_preferred_local_shell = Some((tab, shell.program.clone()));
        self.pending_launch_local_program = Some((
            tab,
            SessionLocalTarget {
                program: shell.program.clone(),
                wsl_distro: None,
            },
        ));
        if self
            .daemon
            .as_ref()
            .is_some_and(|daemon| daemon.new_local_shell(shell.program))
        {
            self.terminal_surface = TerminalSurfaceModel::default();
            self.terminal_decorations = TerminalDecorations::default();
            self.terminal_clipboard = terminal_clipboard::State::default();
            self.log_surface = None;
            self.terminal_scrollback = false;
        } else {
            self.workspace.pending_launch = None;
            self.pending_preferred_local_shell = None;
            self.pending_launch_local_program = None;
        }
        self.refresh_workspace_tabs();
        true
    }

    fn new_workspace_tab(&mut self) {
        let direct_local_supported = self.direct_local_shell_supported();
        let preferred = if direct_local_supported {
            self.view_model
                .preferred_local_shell
                .as_deref()
                .and_then(|program| {
                    self.view_model
                        .local_shells
                        .iter()
                        .find(|shell| shell.program == program)
                        .cloned()
                })
        } else {
            None
        };
        let title = preferred
            .as_ref()
            .map(|shell| shell.name.clone())
            .or_else(|| {
                direct_local_supported
                    .then(|| {
                        self.view_model
                            .local_shells
                            .first()
                            .map(|shell| shell.name.clone())
                    })
                    .flatten()
            })
            .unwrap_or_else(|| "本地终端".into());
        let launched_program = preferred
            .as_ref()
            .map(|shell| shell.program.clone())
            .or_else(|| self.default_local_shell_program());
        if self.workspace_loaded
            && self.workspace.pending_launch.is_none()
            && self.closing_workspace_tab.is_none()
            && self.pending_close_tabs.is_empty()
            && let Some(tab) = self
                .workspace
                .add_local_shell(preferred.as_ref().map(|shell| shell.program.clone()), title)
        {
            self.switch_tab_view(tab);
            self.view_model.selected = None;
            self.pending_preferred_local_shell = None;
            self.pending_launch_local_program = launched_program.map(|program| {
                (
                    tab,
                    SessionLocalTarget {
                        program,
                        wsl_distro: None,
                    },
                )
            });
            self.workspace.pending_launch = Some(tab);
            let launched = self.daemon.as_ref().is_some_and(|daemon| {
                if let Some(shell) = preferred {
                    daemon.new_local_shell(shell.program)
                } else {
                    daemon.new_default_shell()
                }
            });
            if launched {
                self.terminal_surface = TerminalSurfaceModel::default();
                self.terminal_decorations = TerminalDecorations::default();
                self.terminal_clipboard = terminal_clipboard::State::default();
                self.log_surface = None;
                self.terminal_scrollback = false;
            } else {
                self.workspace.pending_launch = None;
                self.pending_launch_local_program = None;
            }
            self.refresh_workspace_tabs();
        }
    }

    fn open_workspace_tab(&mut self, tab: cshell_domain::TabId) {
        if self.workspace.pending_launch.is_none()
            && self.closing_workspace_tab.is_none()
            && self.pending_close_tabs.is_empty()
            && let Some(binding) = self
                .workspace
                .document
                .bindings
                .iter()
                .find(|b| b.tab_id == tab)
                .cloned()
        {
            let direct_local_supported = self.direct_local_shell_supported();
            let launched_target = if let Some(profile_id) = binding.profile_id {
                self.saved_local_target_for_profile(profile_id)
            } else {
                binding
                    .local_program
                    .clone()
                    .filter(|_| direct_local_supported)
                    .or_else(|| self.default_local_shell_program())
                    .map(|program| SessionLocalTarget {
                        program,
                        wsl_distro: None,
                    })
            };
            self.pending_preferred_local_shell = None;
            self.pending_launch_local_program = launched_target.map(|target| (tab, target));
            self.workspace.pending_launch = Some(tab);
            let accepted = self.daemon.as_ref().is_some_and(|daemon| {
                if let Some(id) = binding.profile_id {
                    daemon.open_profile(id)
                } else if let Some(program) =
                    binding.local_program.filter(|_| direct_local_supported)
                {
                    daemon.new_local_shell(program)
                } else {
                    daemon.new_default_shell()
                }
            });
            if !accepted {
                self.workspace.pending_launch = None;
                self.pending_launch_local_program = None;
            }
        }
    }

    fn new_workspace_tab_in_group(&mut self, group_id: cshell_domain::TabGroupId) {
        if !self.workspace_loaded
            || self.workspace.pending_launch.is_some()
            || self.closing_workspace_tab.is_some()
            || !self.pending_close_tabs.is_empty()
        {
            return;
        }
        if self.workspace.focus_group(group_id) {
            self.new_workspace_tab();
        }
    }

    fn open_local_shell_in_group(
        &mut self,
        index: usize,
        group_id: cshell_domain::TabGroupId,
    ) -> bool {
        if !self.direct_local_shell_supported() {
            return self.open_local_shell_index(index);
        }
        if self.view_model.local_shells.get(index).is_none()
            || !self.workspace_loaded
            || self.workspace.pending_launch.is_some()
            || self.closing_workspace_tab.is_some()
            || !self.pending_close_tabs.is_empty()
        {
            return false;
        }
        if self.workspace.focus_group(group_id) {
            self.open_local_shell_index(index)
        } else {
            false
        }
    }

    fn forget_closed_session(&mut self, session: SessionId) {
        self.opened_sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&session);
        self.session_local_programs.remove(&session);
        self.view_model.sessions.retain(|entry| entry.id != session);
    }

    fn is_active_close_connection(&self, connection_id: u64) -> bool {
        self.closing_workspace_tab
            .is_some_and(|pending| pending.connection_id == connection_id)
            || self.terminate_connection_id == Some(connection_id)
    }

    fn retire_or_keep_closing_daemon(&mut self, connection: DesktopDaemonConnection) {
        if self.is_active_close_connection(connection.id()) {
            if let Some(previous) = self.closing_daemon.replace(connection) {
                previous.retire();
            }
        } else {
            connection.retire();
        }
    }

    fn daemon_view_by_id(
        &self,
        connection_id: u64,
    ) -> Option<daemon_connection::DesktopDaemonView> {
        if let Some(daemon) = &self.daemon
            && daemon.id() == connection_id
        {
            return Some(daemon.view());
        }
        if let Some(connection) = self
            .pane_daemons
            .values()
            .find(|connection| connection.id() == connection_id)
        {
            return Some(connection.view());
        }
        if let Some(connection) = self
            .sync_daemons
            .values()
            .find(|connection| connection.id() == connection_id)
        {
            return Some(connection.view());
        }
        if let Some(connection) = &self.closing_daemon
            && connection.id() == connection_id
        {
            return Some(connection.view());
        }
        None
    }

    fn finish_closing_connection(&mut self, connection_id: u64) {
        if self.is_active_close_connection(connection_id) {
            return;
        }
        if self
            .closing_daemon
            .as_ref()
            .is_some_and(|connection| connection.id() == connection_id)
        {
            if let Some(connection) = self.closing_daemon.take() {
                connection.retire();
            }
            return;
        }
        if let Some(daemon) = &self.daemon
            && daemon.id() == connection_id
        {
            if let Some(tab) = self.current_workspace_tab
                && !self.pending_close_tabs.contains(&tab)
            {
                if let Some(&session) = self.workspace.sessions.get(&tab) {
                    if daemon.view().session_id != Some(session) {
                        self.pending_tab = Some(session);
                        daemon.attach_session(session);
                    }
                } else {
                    daemon.detach_for_placeholder();
                }
            }
            return;
        }
        if let Some((&tab, connection)) = self
            .pane_daemons
            .iter()
            .find(|(_, connection)| connection.id() == connection_id)
            && !self.pending_close_tabs.contains(&tab)
            && let Some(&session) = self.workspace.sessions.get(&tab)
            && connection.view().session_id != Some(session)
        {
            connection.attach_session(session);
        }
    }

    fn submit_tab_session_close(
        &mut self,
        tab: cshell_domain::TabId,
        session: SessionId,
    ) -> Option<u64> {
        if self.current_workspace_tab != Some(tab)
            && let Some(connection) = self.pane_daemons.get(&tab)
            && connection.terminate_observed_session(session)
        {
            return Some(connection.id());
        }
        self.ensure_metadata_connection();
        let daemon = self.daemon.as_ref()?;
        daemon
            .terminate_observed_session(session)
            .then_some(daemon.id())
    }

    fn is_tab_disconnected(&self, tab: cshell_domain::TabId) -> bool {
        if self.view_model.disconnected_tabs.contains(&tab) {
            return true;
        }
        if self.view_model.ssh_tab_states.get(&tab).copied()
            == Some(cshell_ui::SshConnectionState::Disconnected)
        {
            return true;
        }
        !self.workspace.sessions.contains_key(&tab) && self.workspace.pending_launch != Some(tab)
    }

    fn resolve_tab_close_targets(
        &self,
        scope: cshell_ui::TabCloseScope,
    ) -> (Vec<cshell_domain::TabId>, Option<cshell_domain::TabId>) {
        match scope {
            cshell_ui::TabCloseScope::Other(tab) => {
                let Some(group) = self.workspace.group_of_tab(tab) else {
                    return (Vec::new(), None);
                };
                let targets = self
                    .workspace
                    .tabs_in_group(Some(group))
                    .into_iter()
                    .filter(|candidate| *candidate != tab)
                    .collect();
                (targets, Some(tab))
            }
            cshell_ui::TabCloseScope::LeftOf(tab) => {
                let Some(group) = self.workspace.group_of_tab(tab) else {
                    return (Vec::new(), None);
                };
                let tabs = self.workspace.tabs_in_group(Some(group));
                let Some(index) = tabs.iter().position(|candidate| *candidate == tab) else {
                    return (Vec::new(), None);
                };
                (tabs[..index].to_vec(), Some(tab))
            }
            cshell_ui::TabCloseScope::RightOf(tab) => {
                let Some(group) = self.workspace.group_of_tab(tab) else {
                    return (Vec::new(), None);
                };
                let tabs = self.workspace.tabs_in_group(Some(group));
                let Some(index) = tabs.iter().position(|candidate| *candidate == tab) else {
                    return (Vec::new(), None);
                };
                (tabs[index + 1..].to_vec(), Some(tab))
            }
            cshell_ui::TabCloseScope::Disconnected(group) => {
                let targets = self
                    .workspace
                    .tabs_in_group(group)
                    .into_iter()
                    .filter(|tab| self.is_tab_disconnected(*tab))
                    .collect();
                (targets, None)
            }
            cshell_ui::TabCloseScope::All(group) => (self.workspace.tabs_in_group(group), None),
        }
    }

    fn batch_close_dialog_title(scope: cshell_ui::TabCloseScope) -> &'static str {
        match scope {
            cshell_ui::TabCloseScope::Other(_) => "关闭其他标签页？",
            cshell_ui::TabCloseScope::LeftOf(_) => "关闭左侧标签页？",
            cshell_ui::TabCloseScope::RightOf(_) => "关闭右侧标签页？",
            cshell_ui::TabCloseScope::Disconnected(_) => "关闭已断开的标签页？",
            cshell_ui::TabCloseScope::All(_) => "关闭所有标签页？",
        }
    }

    fn effective_batch_close_scope(
        &self,
        scope: cshell_ui::TabCloseScope,
    ) -> cshell_ui::TabCloseScope {
        match scope {
            cshell_ui::TabCloseScope::Disconnected(None) => {
                cshell_ui::TabCloseScope::Disconnected(Some(self.workspace.focused_group()))
            }
            cshell_ui::TabCloseScope::All(None) => {
                cshell_ui::TabCloseScope::All(Some(self.workspace.focused_group()))
            }
            other => other,
        }
    }

    fn snapshot_batch_close_targets(
        &self,
        scope: cshell_ui::TabCloseScope,
    ) -> (
        Vec<cshell_domain::TabId>,
        Option<cshell_domain::TabId>,
        PendingBatchCloseConfirm,
        usize,
    ) {
        let (targets, keep) = self.resolve_tab_close_targets(scope);
        let mut snapshots = Vec::with_capacity(targets.len());
        let mut active_sessions = 0;
        for &tab in &targets {
            let session = self.workspace.sessions.get(&tab).copied();
            let active = session.is_some() && !self.is_tab_disconnected(tab);
            if active {
                active_sessions += 1;
            }
            snapshots.push(BatchCloseTargetSnapshot {
                tab,
                session,
                active,
            });
        }
        let confirm = PendingBatchCloseConfirm {
            scope,
            keep,
            targets: snapshots,
        };
        (targets, keep, confirm, active_sessions)
    }

    fn request_close_workspace_tabs(&mut self, scope: cshell_ui::TabCloseScope, confirmed: bool) {
        if self
            .workspace_connection
            .as_ref()
            .is_some_and(|c| c.view().paused)
        {
            return;
        }
        if self.workspace.pending_launch.is_some()
            || self.closing_workspace_tab.is_some()
            || !self.pending_close_tabs.is_empty()
        {
            return;
        }
        if self.daemon.is_some() {
            self.refresh_ssh_controls();
        }
        let scope = self.effective_batch_close_scope(scope);
        let (targets, keep, snapshot, active_sessions) = self.snapshot_batch_close_targets(scope);
        if targets.is_empty() {
            self.view_model.confirm_batch_close = None;
            self.pending_batch_close_confirm = None;
            return;
        }
        if confirmed {
            let expected = self.pending_batch_close_confirm.take();
            if expected.as_ref() != Some(&snapshot) {
                self.pending_paste = None;
                self.pending_batch_close_confirm = Some(snapshot);
                self.view_model.confirm_batch_close = Some(cshell_ui::BatchCloseConfirmState {
                    scope,
                    title: Self::batch_close_dialog_title(scope).into(),
                    total_tabs: targets.len(),
                    active_sessions,
                    refreshed_notice: Some(
                        "目标标签页或运行中会话已变化，请重新核对后再确认关闭。".into(),
                    ),
                    focus_requested: true,
                });
                return;
            }
        } else if !matches!(scope, cshell_ui::TabCloseScope::Disconnected(_)) && active_sessions > 0
        {
            self.pending_paste = None;
            self.pending_batch_close_confirm = Some(snapshot);
            self.view_model.confirm_batch_close = Some(cshell_ui::BatchCloseConfirmState {
                scope,
                title: Self::batch_close_dialog_title(scope).into(),
                total_tabs: targets.len(),
                active_sessions,
                refreshed_notice: None,
                focus_requested: true,
            });
            return;
        }
        if let Some(keep_tab) = keep {
            self.workspace.select(keep_tab);
        }
        self.start_closing_workspace_tabs(targets);
    }

    fn start_closing_workspace_tabs(&mut self, targets: Vec<cshell_domain::TabId>) {
        self.view_model.confirm_batch_close = None;
        self.pending_batch_close_confirm = None;
        self.pending_paste = None;
        let mut seen = std::collections::BTreeSet::new();
        for tab in targets {
            if seen.insert(tab)
                && self.workspace.window_of_tab(tab) == Some(self.workspace.window_id)
            {
                self.pending_close_tabs.push_back(tab);
            }
        }
        let _ = self.advance_pending_close_tabs(true);
    }

    fn advance_pending_close_tabs(&mut self, reconcile_after: bool) -> bool {
        let mut removed_any = false;
        while self.closing_workspace_tab.is_none() {
            let Some(tab) = self.pending_close_tabs.pop_front() else {
                break;
            };
            if self.workspace.window_of_tab(tab) != Some(self.workspace.window_id) {
                continue;
            }
            if let Some(id) = self.workspace.sessions.get(&tab).copied() {
                if let Some(connection_id) = self.submit_tab_session_close(tab, id) {
                    self.closing_workspace_tab = Some(PendingWorkspaceTabClose {
                        tab,
                        session: id,
                        connection_id,
                    });
                    self.pending_paste = None;
                    break;
                }
                self.pending_close_tabs.clear();
                self.view_model.input_warning =
                    Some("未能提交关闭请求，请等待当前操作完成后重试。".into());
                break;
            }
            self.workspace.remove(tab);
            self.discard_closed_tab_view(tab);
            removed_any = true;
        }
        if removed_any && reconcile_after && self.closing_workspace_tab.is_none() {
            if let Some(next) = self.workspace.active() {
                self.activate_workspace_tab(next);
            } else {
                self.current_workspace_tab = None;
                self.view_model.selected = None;
                self.terminal_surface = Default::default();
            }
            self.refresh_workspace_tabs();
            self.ensure_metadata_connection();
        }
        removed_any
    }

    fn poll_closing_workspace_tab(&mut self) -> (bool, bool) {
        let Some(pending) = self.closing_workspace_tab else {
            return (false, false);
        };
        let Some(close_view) = self.daemon_view_by_id(pending.connection_id) else {
            self.closing_workspace_tab = None;
            self.pending_close_tabs.clear();
            self.view_model.input_warning = Some("关闭会话的连接已断开，请重试。".into());
            if let Some(next) = self.workspace.active() {
                self.resume_workspace_tab_runtime(next);
            }
            self.refresh_workspace_tabs();
            return (true, false);
        };
        if close_view.close_pending.is_none()
            && let Some(error) = &close_view.close_error
        {
            self.closing_workspace_tab = None;
            self.pending_close_tabs.clear();
            self.finish_closing_connection(pending.connection_id);
            self.view_model.input_warning = Some(error.clone());
            if let Some(next) = self.workspace.active() {
                self.resume_workspace_tab_runtime(next);
            }
            self.refresh_workspace_tabs();
            return (true, false);
        }
        if close_view.closed_session == Some(pending.session) {
            let paused = !self.workspace.writable
                || self
                    .workspace_connection
                    .as_ref()
                    .is_some_and(|connection| connection.view().paused);
            if paused {
                // Terminating a process is independent of autosave. Preserve
                // the saved placeholder until layout editing becomes writable.
                self.workspace.sessions.remove(&pending.tab);
            } else {
                self.workspace.remove(pending.tab);
            }
            self.forget_closed_session(pending.session);
            self.closing_workspace_tab = None;
            self.discard_closed_tab_view(pending.tab);
            if paused {
                self.pending_close_tabs.clear();
            } else if !self.pending_close_tabs.is_empty() {
                let _ = self.advance_pending_close_tabs(false);
            }
            self.finish_closing_connection(pending.connection_id);
            if self.closing_workspace_tab.is_none() {
                if let Some(next) = self.workspace.active() {
                    self.resume_workspace_tab_runtime(next);
                } else {
                    self.current_workspace_tab = None;
                    self.view_model.selected = None;
                    self.terminal_surface = Default::default();
                }
            }
            self.refresh_workspace_tabs();
            self.ensure_metadata_connection();
            return (true, true);
        }
        (false, false)
    }

    fn close_workspace_tab(&mut self, tab: cshell_domain::TabId) {
        if self
            .workspace_connection
            .as_ref()
            .is_some_and(|c| c.view().paused)
        {
            return;
        }
        if self.workspace.pending_launch.is_some()
            || self.closing_workspace_tab.is_some()
            || !self.pending_close_tabs.is_empty()
        {
            return;
        }
        self.view_model.confirm_batch_close = None;
        self.pending_batch_close_confirm = None;
        if let Some(id) = self.workspace.sessions.get(&tab).copied() {
            if let Some(connection_id) = self.submit_tab_session_close(tab, id) {
                self.closing_workspace_tab = Some(PendingWorkspaceTabClose {
                    tab,
                    session: id,
                    connection_id,
                });
                self.pending_paste = None;
            } else {
                self.view_model.input_warning =
                    Some("未能提交关闭请求，请等待当前操作完成后重试。".into());
            }
        } else {
            self.workspace.remove(tab);
            self.discard_closed_tab_view(tab);
            if let Some(next) = self.workspace.active() {
                self.activate_workspace_tab(next);
            } else {
                self.current_workspace_tab = None;
                self.terminal_surface = Default::default();
            }
            self.refresh_workspace_tabs();
            self.ensure_metadata_connection();
        }
    }

    fn sync_workspace(&mut self) -> bool {
        let mut changed = false;
        if let Some(connection) = &self.workspace_connection {
            let view = connection.view();
            let status = self
                .workspace_layout_error
                .clone()
                .or(view.error.clone())
                .unwrap_or_else(|| view.status.clone());
            changed |= status != self.view_model.workspace_status;
            self.view_model.workspace_status = status;
            if view.ready && !self.workspace_loaded {
                self.initialize_workspace(&view);
                changed = true;
            }
        }
        // A window without terminal tabs still needs the daemon's session list
        // and close commands for sessions retained by previous versions/windows.
        self.ensure_metadata_connection();
        let visible = self.workspace.visible_tabs();
        let hidden: Vec<_> = self
            .pane_daemons
            .keys()
            .copied()
            .filter(|tab| {
                !self.workspace.sessions.contains_key(tab)
                    || self.workspace.window_of_tab(*tab) != Some(self.workspace.window_id)
            })
            .collect();
        for tab in hidden {
            if let Some(connection) = self.pane_daemons.remove(&tab) {
                self.retire_or_keep_closing_daemon(connection);
            }
        }
        // Keep one IPC attachment per open tab, including hidden recipients and
        // activity monitors. This attaches existing sessions, never starts SSH.
        let opened: Vec<_> = self
            .workspace
            .sessions
            .keys()
            .copied()
            .filter(|tab| self.workspace.window_of_tab(*tab) == Some(self.workspace.window_id))
            .collect();
        for tab in &opened {
            if Some(*tab) == self.current_workspace_tab || self.pane_daemons.contains_key(tab) {
                continue;
            }
            if let Some(connection) = self.sync_daemons.remove(tab) {
                self.pane_daemons.insert(*tab, connection);
                continue;
            }
            if let (Some(session), Some(config)) = (
                self.workspace.sessions.get(tab),
                self.daemon_config.as_ref(),
            ) && let Ok(connection) = DesktopDaemonConnection::start_idle(config.clone())
            {
                connection.attach_session(*session);
                self.pane_daemons.insert(*tab, connection);
            }
        }
        for (tab, connection) in &self.pane_daemons {
            let view = connection.view();
            if let (Some(id), Some(target)) = (view.session_id, view.session_local_target.as_ref())
                && self.workspace.sessions.get(tab).copied() == Some(id)
                && !target.program.trim().is_empty()
            {
                self.session_local_programs.insert(
                    id,
                    SessionLocalTarget {
                        program: target.program.clone(),
                        wsl_distro: target.wsl_distro.clone(),
                    },
                );
            }
            // Hidden workers retain one latest snapshot for activity and fast
            // activation; only visible panes need surface updates and redraws.
            if !visible.contains(tab) {
                continue;
            }
            if view.session_id != self.workspace.sessions.get(tab).copied() {
                continue;
            }
            let cached = self.cached_tab_views.entry(*tab).or_default();
            if let Some(snapshot) = view.snapshot {
                changed |= cached.surface.submit_snapshot(snapshot);
            }
            if let (Some(page), Some(surface)) = (view.log_page, cached.log_surface.as_mut()) {
                let key = (page.source_id, page.revision);
                if cached.last_log_page != Some(key)
                    && view.log_page_terminal_history == cached.terminal_scrollback
                {
                    if let Err(error) = surface.submit_page(page) {
                        tracing::warn!(%error, "background pane log page rejected");
                    }
                    cached.last_log_page = Some(key);
                    changed = true;
                }
            }
        }
        let view = self.daemon.as_ref().map(DesktopDaemonConnection::view);
        if let Some(view) = &view {
            changed |= self.sync_daemon_local_shell_capability(view);
            if self.finish_cancelled_launch(view) {
                return true;
            }
            if self.ssh_control.is_some() {
                self.poll_ssh_control(view);
                return true;
            }
        }
        changed |= self.sync_termination();
        if let Some(view) = &view {
            changed |= self.sync_opened_sessions(view);
            changed |= self.clear_failed_pending_launch(view);
        }
        let (close_changed, close_completed) = self.poll_closing_workspace_tab();
        changed |= close_changed;
        if close_completed {
            return true;
        }
        if let Some(view) = self.daemon.as_ref().map(DesktopDaemonConnection::view) {
            // Removing a retained session without a workspace tab must not leave
            // the previously active terminal detached from its existing process.
            if let Some(closed) = view.closed_session
                && self.closing_workspace_tab.is_none()
                && let Some(tab) = self.current_workspace_tab
                && self
                    .workspace
                    .sessions
                    .get(&tab)
                    .is_some_and(|session| *session != closed)
            {
                self.resume_workspace_tab_runtime(tab);
            }
            if view.closed_session.is_some()
                && self.closing_workspace_tab.is_none()
                && !self.view_model.terminate_pending
                && self.current_workspace_tab.is_none()
                && let Some(daemon) = &self.daemon
                && !self.is_active_close_connection(daemon.id())
            {
                daemon.detach_for_placeholder();
            }
            changed |= self
                .profile_panel
                .set_launch_error(view.launch_error.clone(), view.session_profile_id);
            let matching = self
                .current_workspace_tab
                .and_then(|tab| self.workspace.sessions.get(&tab))
                .copied()
                == view.session_id
                && view.session_id.is_some();
            if !matching {
                changed |= self.view_model.daemon_connected
                    || self.view_model.daemon_status_detail != view.detail;
                self.view_model.daemon_connected = false;
                self.view_model.can_reconnect_ssh = false;
                self.view_model
                    .daemon_status_detail
                    .clone_from(&view.detail);
            }
            if view.connected
                && !view.session_opening
                && view.close_pending.is_none()
                && self.workspace.writable
                && !self
                    .workspace_connection
                    .as_ref()
                    .is_some_and(|connection| connection.view().paused)
                && let Some(id) = view.session_id
            {
                let should_observe = self.workspace.pending_launch.is_some()
                    || self.current_workspace_tab.is_none()
                    || self
                        .current_workspace_tab
                        .and_then(|t| self.workspace.sessions.get(&t))
                        .is_some_and(|bound| *bound == id);
                if should_observe {
                    let summary = view.sessions.as_ref().and_then(|sessions| {
                        sessions
                            .iter()
                            .find(|s| s.session_id == id.as_uuid().as_bytes())
                    });
                    let profile = summary
                        .and_then(|s| s.profile_id.as_deref())
                        .and_then(|b| <[u8; 16]>::try_from(b).ok())
                        .map(cshell_domain::ProfileId::from_bytes)
                        .or(view.session_profile_id);
                    let daemon_local_target = summary
                        .and_then(|s| s.local_target.as_ref())
                        .or(view.session_local_target.as_ref())
                        .cloned();
                    let before = self.workspace.document.clone();
                    let previous_session = self
                        .current_workspace_tab
                        .and_then(|t| self.workspace.sessions.get(&t))
                        .copied();
                    let observed_title = view.session_title.unwrap_or_else(|| "Terminal".into());
                    if let Some(tab) = self.workspace.observe(id, profile, observed_title.clone()) {
                        self.switch_tab_view(tab);
                        self.record_observed_local_session_program(
                            tab,
                            id,
                            profile,
                            &observed_title,
                            daemon_local_target.as_ref(),
                        );
                        changed |= self.commit_pending_preferred_local_shell(tab, profile);
                        if let Some(report) = self.pending_terminal_context.take()
                            && profile == Some(report.context.profile_id)
                            && !self.terminal_policy_panel.bind_launch(tab, id, report)
                        {
                            self.view_model.input_warning =
                                Some("新会话已打开，但临时主题绑定预算已满".into());
                        }
                        if before != self.workspace.document || previous_session != Some(id) {
                            self.refresh_workspace_tabs();
                            changed = true;
                        }
                    }
                }
            }
        }
        changed |= self.refresh_sync_input();
        changed |= self.refresh_tab_activity();
        if let Some(hosts) = &self.host_groups {
            let view = hosts.view();
            let stamp = (view.generation, view.busy);
            changed |= self.last_host_stamp != Some(stamp);
            self.last_host_stamp = Some(stamp);
        }
        if let Some(tasks) = &self.tasks {
            let view = tasks.view();
            let stamp = (view.generation, view.busy);
            changed |= self.last_task_stamp != Some(stamp);
            self.last_task_stamp = Some(stamp);
            if self.task_panel.open {
                changed |= self.task_panel.update_output(&view);
            }
        }
        changed
    }

    fn sync_blocks_input(&self) -> bool {
        self.host_panel.open
            || self.task_panel.open
            || self.sync_input.as_ref().is_some_and(|sync| {
                sync.lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .blocks_input()
            })
    }

    fn send_current_terminal_interrupt(&mut self, target: SessionId) -> bool {
        if self.active_terminal_session_id() != Some(target) || !self.terminal_keyboard_available()
        {
            self.view_model.input_warning = Some("终端已切换或当前输入被阻止，中断未发送。".into());
            return false;
        }
        self.clear_clipboard_selection();
        self.return_to_live_terminal();
        // This explicit context action belongs only to the captured terminal,
        // even when synchronized typing is armed for other sessions.
        let accepted = self.daemon.as_ref().is_some_and(|daemon| {
            daemon.send_input(InputAction::Control(
                cshell_domain::ControlAction::Interrupt,
            ))
        });
        if accepted {
            self.terminal_tools_panel
                .record_input_omission(target, false);
        } else {
            self.view_model.input_warning =
                Some("中断未发送：连接不可用或输入队列繁忙，请重试。".into());
        }
        accepted
    }

    fn submit_terminal_action(&mut self, action: InputAction) -> bool {
        self.clear_clipboard_selection();
        self.return_to_live_terminal();
        if self.host_panel.open || self.task_panel.open {
            return false;
        }
        let Some(session) = self.active_terminal_session_id() else {
            return false;
        };
        if let (Some(sync), Some(tab)) = (&self.sync_input, self.current_workspace_tab) {
            let mut sync = sync
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if sync.is_realtime() {
                let submitted = sync.route(tab, action);
                drop(sync);
                if submitted {
                    self.terminal_tools_panel
                        .record_input_omission(session, true);
                }
                return submitted;
            }
        }
        let submitted = self
            .daemon
            .as_ref()
            .is_some_and(|daemon| daemon.send_input(action));
        if submitted {
            self.terminal_tools_panel
                .record_input_omission(session, false);
        }
        submitted
    }

    fn is_ssh_workspace_tab(&self, tab: cshell_domain::TabId) -> bool {
        if self.view_model.ssh_tab_states.contains_key(&tab) {
            return true;
        }
        if self.workspace.sessions.get(&tab).is_some_and(|id| {
            self.view_model.reusable_ssh_sessions.contains(id) || self.ssh_targets.contains_key(id)
        }) {
            return true;
        }
        self.workspace
            .document
            .bindings
            .iter()
            .find(|binding| binding.tab_id == tab)
            .and_then(|binding| binding.profile_id)
            .is_some_and(|profile_id| {
                self.view_model
                    .saved_ssh_profiles
                    .iter()
                    .any(|p| p.id == profile_id && p.kind == cshell_domain::ProfileKind::Ssh)
                    || self
                        .profiles
                        .as_ref()
                        .and_then(|profiles| profiles.view().catalog)
                        .is_some_and(|catalog| {
                            catalog.profiles.iter().any(|p| {
                                p.id == profile_id && p.kind == cshell_domain::ProfileKind::Ssh
                            })
                        })
            })
    }

    fn tab_daemon_view(
        &self,
        tab: cshell_domain::TabId,
    ) -> Option<daemon_connection::DesktopDaemonView> {
        if self.current_workspace_tab == Some(tab) {
            self.daemon.as_ref().map(DesktopDaemonConnection::view)
        } else {
            self.pane_daemons
                .get(&tab)
                .or_else(|| self.sync_daemons.get(&tab))
                .map(DesktopDaemonConnection::view)
        }
    }

    fn tab_running_session(&self, tab: cshell_domain::TabId) -> Option<SessionId> {
        let session = self.workspace.sessions.get(&tab).copied()?;
        if self.is_tab_disconnected(tab) {
            return None;
        }
        self.tab_daemon_view(tab)
            .is_some_and(|view| {
                view.connected && view.session_id == Some(session) && view.session_running
            })
            .then_some(session)
    }

    fn local_shell_dialect_and_distro_for_tab(
        &self,
        tab: Option<cshell_domain::TabId>,
    ) -> (local_drop::LocalShellDialect, Option<String>) {
        let binding = tab.and_then(|id| {
            self.workspace
                .document
                .bindings
                .iter()
                .find(|binding| binding.tab_id == id)
        });
        let active_session = tab.and_then(|id| self.workspace.sessions.get(&id)).copied();
        let tab_view = tab.and_then(|id| self.tab_daemon_view(id));
        let session_target = active_session.and_then(|session| {
            self.session_local_programs
                .get(&session)
                .cloned()
                .or_else(|| {
                    let view = tab_view.as_ref()?;
                    let target = view
                        .sessions
                        .as_ref()
                        .and_then(|sessions| {
                            sessions
                                .iter()
                                .find(|summary| summary.session_id == session.as_uuid().as_bytes())
                        })
                        .and_then(|summary| summary.local_target.as_ref())
                        .or_else(|| {
                            (view.session_id == Some(session))
                                .then_some(view.session_local_target.as_ref())
                                .flatten()
                        })?;
                    (!target.program.trim().is_empty()).then(|| SessionLocalTarget {
                        program: target.program.clone(),
                        wsl_distro: target.wsl_distro.clone(),
                    })
                })
        });
        if let Some(target) = session_target {
            let dialect = local_drop::detect_shell_dialect(Some(&target.program), cfg!(windows));
            let distro = (dialect == local_drop::LocalShellDialect::Wsl)
                .then_some(target.wsl_distro)
                .flatten();
            return (dialect, distro);
        }
        // Only consult the mutable saved Profile when no live daemon session is attached yet.
        // For an attached session whose launch metadata is absent (e.g. legacy daemon), never
        // infer program or WSL distro from a saved Profile that may have been edited since launch.
        let saved_local = active_session
            .is_none()
            .then(|| {
                binding
                    .and_then(|binding| binding.profile_id)
                    .and_then(|profile_id| {
                        self.profiles
                            .as_ref()?
                            .view()
                            .catalog?
                            .local_connections
                            .into_iter()
                            .find(|connection| connection.profile_id == profile_id)
                    })
            })
            .flatten();
        let wsl_distro = saved_local
            .as_ref()
            .and_then(|connection| local_drop::extract_wsl_distro_from_args(&connection.args));
        let program = saved_local
            .map(|connection| connection.program)
            .filter(|program| !program.trim().is_empty())
            .or_else(|| binding.and_then(|binding| binding.local_program.clone()))
            .or_else(|| {
                tab_view
                    .and_then(|view| view.session_title)
                    .and_then(|title| self.infer_local_program_from_title(&title))
            })
            .or_else(|| {
                binding.and_then(|binding| self.infer_local_program_from_title(&binding.title))
            })
            .or_else(|| self.default_local_shell_program());
        let dialect = local_drop::detect_shell_dialect(program.as_deref(), cfg!(windows));
        let distro = (dialect == local_drop::LocalShellDialect::Wsl)
            .then_some(wsl_distro)
            .flatten();
        (dialect, distro)
    }

    #[cfg(test)]
    fn local_shell_dialect_for_tab(
        &self,
        tab: Option<cshell_domain::TabId>,
    ) -> local_drop::LocalShellDialect {
        self.local_shell_dialect_and_distro_for_tab(tab).0
    }

    fn submit_local_drop_paste(
        &mut self,
        expected_tab: cshell_domain::TabId,
        expected_session: SessionId,
        text: String,
    ) -> bool {
        self.clear_clipboard_selection();
        self.return_to_live_terminal();
        if self.host_panel.open || self.task_panel.open {
            return false;
        }
        if self.current_workspace_tab != Some(expected_tab)
            || self.is_ssh_workspace_tab(expected_tab)
            || self.active_terminal_session_id() != Some(expected_session)
        {
            self.view_model.input_warning =
                Some("目标本地终端已变化或无法激活，拖入路径未发送".to_owned());
            return false;
        }
        let submitted = self.daemon.as_ref().is_some_and(|daemon| {
            daemon.send_input(InputAction::Paste {
                text,
                bracketed: true,
            })
        });
        if submitted {
            self.terminal_tools_panel
                .record_input_omission(expected_session, false);
            self.view_model.input_warning = None;
            self.cursor_blink.note_activity(std::time::Instant::now());
            self.egui_context.memory_mut(|m| {
                if let Some(id) = m.focused() {
                    m.surrender_focus(id);
                }
            });
            if let Some(sync) = &self.sync_input {
                sync.lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .focus_terminal();
            }
        } else {
            self.view_model.input_warning =
                Some("终端未连接或输入队列已满，拖入路径未发送".to_owned());
            tracing::warn!("local drop path paste was not accepted by the daemon client");
        }
        submitted
    }

    fn handle_local_terminal_drop(
        &mut self,
        target_tab: Option<cshell_domain::TabId>,
        dialect: local_drop::LocalShellDialect,
        wsl_distro: Option<&str>,
        paths: &[std::path::PathBuf],
        blocked: bool,
        scale: f32,
    ) -> bool {
        if blocked {
            self.view_model.input_warning =
                Some("请先关闭当前打开的对话框或面板，再拖入路径".to_owned());
            return false;
        }
        let Some(tab) = target_tab else {
            self.view_model.input_warning =
                Some("当前没有可用的本地终端，拖入路径未发送".to_owned());
            return false;
        };
        if self.is_ssh_workspace_tab(tab) {
            return false;
        }
        let Some(expected_session) = self.tab_running_session(tab) else {
            self.view_model.input_warning =
                Some("当前本地终端未运行，请先重新打开终端后再拖入路径".to_owned());
            return false;
        };
        if self.view_model.ssh_control_busy {
            self.view_model.input_warning =
                Some("当前有会话操作正在进行，拖入路径未发送".to_owned());
            return false;
        }
        if Some(tab) != self.current_workspace_tab {
            self.activate_workspace_tab(tab);
            if self.current_workspace_tab != Some(tab)
                || self.active_terminal_session_id() != Some(expected_session)
            {
                self.view_model.input_warning = Some(
                    "无法切换到目标本地分屏（工作区布局可能已暂停或正忙），拖入路径未发送"
                        .to_owned(),
                );
                return false;
            }
            if let Some(pane) = self
                .view_model
                .pane_views
                .iter()
                .find(|pane| pane.tab_id == Some(tab))
            {
                self.terminal_viewport =
                    Some(TerminalViewport::from_logical_rect(pane.rect, scale));
            }
        } else if self.active_terminal_session_id() != Some(expected_session) {
            self.view_model.input_warning =
                Some("当前本地终端会话已变化，拖入路径未发送".to_owned());
            return false;
        }
        let formatted =
            match local_drop::format_dropped_paths_for_target(paths, dialect, wsl_distro) {
                Ok(formatted) => formatted,
                Err(error) => {
                    self.view_model.input_warning = Some(error);
                    return false;
                }
            };
        if formatted.requires_review {
            let session_title = self
                .view_model
                .sessions
                .iter()
                .find(|s| s.id == expected_session)
                .map_or_else(|| expected_session.to_string(), |s| s.title.clone());
            self.terminal_clipboard
                .review
                .reset_for_drop(formatted.cmd_expansion);
            self.pending_paste = Some(PendingPaste {
                text: formatted.text,
                session_id: expected_session,
                session_title,
                local_only: true,
                target_tab: Some(tab),
            });
            self.view_model.input_warning = None;
            return true;
        }
        self.submit_local_drop_paste(tab, expected_session, formatted.text)
    }

    fn refresh_tab_activity(&mut self) -> bool {
        let opened: std::collections::BTreeSet<_> = self
            .workspace
            .sessions
            .keys()
            .copied()
            .filter(|tab| self.workspace.window_of_tab(*tab) == Some(self.workspace.window_id))
            .collect();
        let viewed = if self.window_active {
            self.workspace.visible_tabs().into_iter().collect()
        } else {
            std::collections::BTreeSet::new()
        };
        for tab in &opened {
            let connection = if Some(*tab) == self.current_workspace_tab {
                self.daemon.as_ref()
            } else {
                self.pane_daemons
                    .get(tab)
                    .or_else(|| self.sync_daemons.get(tab))
            };
            if let Some(view) = connection.map(DesktopDaemonConnection::view)
                && view.session_id == self.workspace.sessions.get(tab).copied()
                && let (Some(session), Some(snapshot)) = (view.session_id, view.snapshot)
            {
                self.tab_activity
                    .observe(*tab, session, &snapshot, viewed.contains(tab));
            }
        }
        let unread = self.tab_activity.refresh(&opened, &viewed);
        let changed = unread != self.view_model.unread_output_tabs;
        self.view_model.unread_output_tabs = unread;
        changed
    }

    fn refresh_sync_input(&mut self) -> bool {
        let Some(sync) = self.sync_input.as_ref().cloned() else {
            return false;
        };
        let mut sync = sync
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let visible = self.workspace.visible_tabs();
        let obsolete: Vec<_> = self
            .sync_daemons
            .keys()
            .copied()
            .filter(|tab| {
                !self.workspace.sessions.contains_key(tab)
                    || self.workspace.window_of_tab(*tab) != Some(self.workspace.window_id)
                    || visible.contains(tab)
                    || self.pane_daemons.contains_key(tab)
            })
            .collect();
        for tab in obsolete {
            if let Some(connection) = self.sync_daemons.remove(&tab) {
                connection.retire();
            }
        }
        for (tab, session) in &self.workspace.sessions {
            if visible.contains(tab)
                || self.workspace.window_of_tab(*tab) != Some(self.workspace.window_id)
                || self.pane_daemons.contains_key(tab)
                || self.sync_daemons.contains_key(tab)
            {
                continue;
            }
            if let Some(config) = &self.daemon_config
                && let Ok(connection) =
                    DesktopDaemonConnection::start_idle(config.clone().with_log_pages(false))
            {
                connection.attach_session(*session);
                self.sync_daemons.insert(*tab, connection);
            }
        }
        let catalog = self
            .profiles
            .as_ref()
            .and_then(|profiles| profiles.view().catalog);
        let targets = self
            .workspace
            .sessions
            .iter()
            .filter_map(|(tab, session)| {
                if self.workspace.window_of_tab(*tab) != Some(self.workspace.window_id) {
                    return None;
                }
                let binding = self
                    .workspace
                    .document
                    .bindings
                    .iter()
                    .find(|binding| binding.tab_id == *tab)?;
                let group = self
                    .workspace
                    .document
                    .tab_groups
                    .iter()
                    .find(|group| group.tabs.contains(tab))?;
                let kind = match binding.profile_id {
                    None => cshell_application::SyncInputTargetKind::Local,
                    Some(id) => match catalog
                        .as_ref()?
                        .profiles
                        .iter()
                        .find(|profile| profile.id == id)?
                        .kind
                    {
                        cshell_domain::ProfileKind::Local => {
                            cshell_application::SyncInputTargetKind::Local
                        }
                        cshell_domain::ProfileKind::Ssh => {
                            cshell_application::SyncInputTargetKind::Ssh
                        }
                    },
                };
                let connection = if self.current_workspace_tab == Some(*tab) {
                    self.daemon.as_ref()
                } else {
                    self.pane_daemons
                        .get(tab)
                        .or_else(|| self.sync_daemons.get(tab))
                };
                Some(sync_input::DesktopSyncTarget {
                    opened: cshell_application::OpenedSyncInputTarget {
                        tab_id: *tab,
                        session_id: *session,
                        window_id: self.workspace.window_id,
                        group_id: group.id,
                        kind,
                        title: binding.title.clone(),
                        eligibility: cshell_application::SyncInputEligibility::Disconnected,
                    },
                    sender: connection.map(DesktopDaemonConnection::input_sender),
                    control_error: connection
                        .and_then(|connection| connection.view().control_error),
                    configured_endpoint: binding
                        .profile_id
                        .and_then(|id| {
                            self.view_model
                                .saved_ssh_profiles
                                .iter()
                                .find(|profile| profile.id == id)
                        })
                        .map(|profile| profile.target.clone()),
                })
            })
            .collect();
        sync.replace_window(self.workspace.window_id, targets);
        self.view_model.input_target_tabs = sync.target_badges();
        let stamp = sync.view_stamp(self.current_workspace_tab);
        let changed = self.last_sync_view.as_ref() != Some(&stamp);
        self.last_sync_view = Some(stamp);
        changed
    }
}

impl LogReflowWorker {
    fn start() -> Result<Self, std::io::Error> {
        let (request_sender, request_receiver) = std::sync::mpsc::channel::<TabReflowRequest>();
        let (result_sender, result_receiver) = std::sync::mpsc::channel();
        let worker = std::thread::Builder::new()
            .name("cshell-log-reflow".to_owned())
            .spawn(move || {
                while let Ok(request) = request_receiver.recv() {
                    if result_sender
                        .send(TabReflowResult {
                            tab_id: request.tab_id,
                            result: request.request.execute(),
                        })
                        .is_err()
                    {
                        break;
                    }
                }
            })?;
        Ok(Self {
            requests: Some(request_sender),
            results: result_receiver,
            worker: Some(worker),
        })
    }

    fn submit(&self, request: LogReflowRequest, tab_id: Option<cshell_domain::TabId>) -> bool {
        self.requests
            .as_ref()
            .is_some_and(|sender| sender.send(TabReflowRequest { tab_id, request }).is_ok())
    }
}

impl Drop for LogReflowWorker {
    fn drop(&mut self) {
        self.requests.take();
        if let Some(worker) = self.worker.take() {
            let _result = worker.join();
        }
    }
}

impl ApplicationHandler<DesktopEvent> for DesktopApp {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_some() {
            return;
        }
        let window_number = self
            .workspace
            .document
            .windows
            .iter()
            .position(|w| w.id == self.workspace.window_id)
            .map_or(1, |index| index + 1);
        match event_loop.create_window(
            WindowAttributes::default()
                .with_title(format!("CShell - Window {window_number}"))
                .with_window_icon(app_icon::window_icon())
                .with_inner_size(winit::dpi::LogicalSize::new(1280.0, 800.0))
                .with_min_inner_size(winit::dpi::LogicalSize::new(900.0, 600.0))
                .with_theme(Some(winit::window::Theme::Dark))
                .with_visible(false),
        ) {
            Ok(window) => {
                let window = Arc::new(window);
                self.window_active = true;
                info!(window_id = ?window.id(), "desktop shell created");
                ui_fonts::install(&self.egui_context);
                let mut egui_state = egui_winit::State::new(
                    self.egui_context.clone(),
                    egui::ViewportId::ROOT,
                    window.as_ref(),
                    Some(window.scale_factor() as f32),
                    window.theme(),
                    None,
                );
                if let Some(proxy) = &self.accesskit_proxy {
                    egui_state.init_accesskit(event_loop, &window, proxy.clone());
                }
                self.egui_state = Some(egui_state);
                cshell_ui::install_workbench_style(&self.egui_context);
                let now = std::time::Instant::now();
                self.last_renderer_attempt = Some(now);
                match initialize_renderer(Arc::clone(&window), false) {
                    Ok(renderer) => {
                        self.renderer_recovery.note_ready(now);
                        self.renderer = Some(renderer);
                    }
                    Err(error) => tracing::error!(%error, "cannot initialize terminal renderer"),
                }
                window.set_visible(true);
                window.request_redraw();
                self.window = Some(window);
            }
            Err(error) => {
                tracing::error!(%error, "cannot create desktop window");
                if !self.secondary_window {
                    event_loop.exit();
                }
            }
        }
    }

    fn user_event(&mut self, _event_loop: &ActiveEventLoop, event: DesktopEvent) {
        let Some(window) = &self.window else {
            return;
        };
        let DesktopEvent::AccessKit(event) = event;
        if event.window_id != window.id() {
            return;
        }
        match event.window_event {
            egui_winit::accesskit_winit::WindowEvent::InitialTreeRequested => {
                self.terminal_accessibility.invalidate();
                self.egui_context.enable_accesskit();
            }
            egui_winit::accesskit_winit::WindowEvent::ActionRequested(request) => {
                if request.action == egui::accesskit::Action::Focus
                    && request.target_node
                        == terminal_accessibility::terminal_node_id().accesskit_id()
                    && (self.log_surface.is_none() || self.terminal_scrollback)
                    && self.pending_paste.is_none()
                    && !(self.terminal_tools_panel.open || self.resources.open)
                    && !self.profile_batch_panel.open
                    && !self.terminal_policy_panel.open
                    && !self.workspace_recovery_panel.open
                    && !self.view_model.help_open()
                    && !self.view_model.confirm_open()
                    && !self.view_model.tab_navigator.open
                {
                    self.egui_context.memory_mut(|memory| {
                        if let Some(focused) = memory.focused() {
                            memory.surrender_focus(focused);
                        }
                    });
                } else if let Some(state) = &mut self.egui_state {
                    state.on_accesskit_action_request(request);
                }
            }
            egui_winit::accesskit_winit::WindowEvent::AccessibilityDeactivated => {
                self.egui_context.disable_accesskit();
            }
        }
        window.request_redraw();
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        let now = std::time::Instant::now();
        let mut redraw_needed = self.sync_workspace();
        redraw_needed |= self.poll_terminal_all();
        redraw_needed |= self.zmodem.poll(
            self.daemon_config
                .as_ref()
                .or(self.workspace_config.as_ref()),
        );
        redraw_needed |= self.terminal_upload.poll();
        redraw_needed |= self.poll_egui_repaint(now);
        if let Some(policy) = &self.clipboard_policy {
            policy.select(self.active_terminal_session_id());
            let generation = policy.generation();
            if self.last_clipboard_policy_generation != Some(generation) {
                self.last_clipboard_policy_generation = Some(generation);
                redraw_needed = true;
            }
        }
        if let Some(clipboard) = &self.clipboard {
            let selected = self.active_terminal_session_id();
            clipboard.select(selected.filter(|_| self.window_active));
            let generation = clipboard.generation();
            if self.last_clipboard_generation != Some(generation) {
                self.last_clipboard_generation = Some(generation);
                redraw_needed = true;
            }
            if let Some(error) = clipboard.take_error() {
                self.view_model.input_warning = Some(error);
            }
            if let Some(text) = clipboard.take_approved(selected, self.window_active)
                && let Some(state) = &mut self.egui_state
            {
                state.set_clipboard_text(text.to_string());
            }
        }
        if self.tunnel_panel.open {
            let generation = self.tunnel_panel.generation();
            if self.last_tunnel_generation != generation {
                self.last_tunnel_generation = generation;
                redraw_needed = true;
            }
        }
        redraw_needed |= self
            .workspace_recovery_panel
            .poll(self.workspace_connection.as_deref());
        redraw_needed |= self.terminal_policy_panel.poll(
            self.daemon_config
                .as_ref()
                .or(self.workspace_config.as_ref()),
        );
        redraw_needed |= self
            .terminal_tools_panel
            .poll(self.workspace_config.as_ref());
        while let Some(notice) = self.terminal_tools_panel.take_notice() {
            self.view_model.input_warning = Some(notice.message);
            if notice.bell
                && let Some(window) = &self.window
            {
                window.request_user_attention(Some(winit::window::UserAttentionType::Critical));
            }
            redraw_needed = true;
        }
        if !self.highlight_attempted && self.workspace_config.is_some() {
            self.highlight_attempted = true;
            self.highlight_worker = cshell_render::HighlightWorker::start().ok();
        }
        if let Some(worker) = &self.highlight_worker {
            let generation = worker.generation();
            if generation != self.last_highlight_generation {
                self.last_highlight_generation = generation;
                redraw_needed = true;
            }
        }
        if self.profile_batch_panel.open {
            let generation = self.profile_batch_panel.generation();
            if self.last_profile_batch_generation != generation {
                self.last_profile_batch_generation = generation;
                redraw_needed = true;
            }
        }
        if self.ssh_provider_panel.open {
            let generation = self.ssh_provider_panel.generation();
            if self.last_ssh_provider_generation != generation {
                self.last_ssh_provider_generation = generation;
                redraw_needed = true;
            }
        }
        if self.host_ca_panel.open {
            let generation = self.host_ca_panel.generation();
            if self.last_host_ca_generation != generation {
                self.last_host_ca_generation = generation;
                redraw_needed = true;
            }
        }
        if self.keyboard_auth.sync(
            self.daemon_config
                .as_ref()
                .or(self.workspace_config.as_ref()),
        ) {
            redraw_needed = true;
            if let Some(window) = &self.sftp_window {
                window.window.request_redraw();
            }
        }
        self.keyboard_auth.refresh_profiles(self.profiles.as_ref());
        self.sync_sftp_lifecycle();
        self.sync_sftp_window(event_loop);
        if self.sftp_panel.open {
            let generation = self.sftp.as_ref().map(DesktopSftpConnection::generation);
            if self.last_sftp_generation != generation {
                self.last_sftp_generation = generation;
                if let Some(window) = &self.sftp_window {
                    window.window.request_redraw();
                }
            }
            if let Some(window) = &mut self.sftp_window {
                window.poll(now);
            }
        }
        while let Some(completed) = self
            .log_reflow
            .as_ref()
            .and_then(|worker| worker.results.try_recv().ok())
        {
            redraw_needed |= self.apply_log_reflow(completed);
        }
        redraw_needed |= self.poll_terminal_search();
        if let Some(view) = self.profiles.as_ref().map(DesktopProfileConnection::view) {
            let status = view.vault.as_ref().map(|v| {
                if v.manually_locked {
                    "凭据：手动锁定"
                } else if !v.exists || v.system {
                    "凭据：系统托管"
                } else if v.unlocked {
                    "凭据：已解锁"
                } else {
                    "凭据：需主密码"
                }
                .to_owned()
            });
            if self.view_model.vault_status != status {
                self.view_model.vault_status = status;
                redraw_needed = true;
            }

            redraw_needed |= self.update_profile_themes(&view);
            self.profile_panel
                .set_preferred_local_shell(self.view_model.preferred_local_shell.clone());
            redraw_needed |= self.profile_panel.sync(&view);
            if let Some(profile_id) = self.profile_panel.take_ready_to_open() {
                self.view_model.menu_command =
                    Some(WorkbenchMenuCommand::OpenSavedProfile(profile_id));
                redraw_needed = true;
            }
            if self.saved_profiles_generation != Some(view.generation) {
                self.saved_profiles_generation = Some(view.generation);
                let local_shells: Vec<_> = view
                    .local_shells
                    .iter()
                    .map(|shell| cshell_ui::LocalShellOptionViewModel {
                        name: shell.name.clone(),
                        program: shell.program.clone(),
                    })
                    .collect();
                redraw_needed |= self.view_model.local_shells != local_shells;
                self.view_model.local_shells = local_shells;
                self.view_model.profile_folders = view
                    .catalog
                    .as_ref()
                    .map_or_else(Vec::new, |c| c.folders.clone());
                let mut saved_ssh_profiles: Vec<_> =
                    view.catalog.as_ref().map_or_else(Vec::new, |catalog| {
                        catalog
                            .profiles
                            .iter()
                            .filter_map(|profile| {
                                let target = match profile.kind {
                                    cshell_domain::ProfileKind::Ssh => {
                                        let connection = catalog
                                            .ssh_connections
                                            .iter()
                                            .find(|c| c.profile_id == profile.id)?;
                                        ssh_session_controls::configured_target(connection)
                                    }
                                    cshell_domain::ProfileKind::Local => catalog
                                        .local_connections
                                        .iter()
                                        .find(|c| c.profile_id == profile.id)
                                        .and_then(|c| {
                                            std::path::Path::new(&c.program)
                                                .file_name()
                                                .and_then(|name| name.to_str())
                                                .map(str::to_owned)
                                        })
                                        .unwrap_or_else(|| "本地终端".to_owned()),
                                };
                                Some(cshell_ui::SavedSshProfileViewModel {
                                    id: profile.id,
                                    name: profile.name.clone(),
                                    target,
                                    favorite: profile.favorite,
                                    folder_id: profile.folder_id,
                                    kind: profile.kind,
                                })
                            })
                            .collect()
                    });
                saved_ssh_profiles.sort_by(|left, right| {
                    right
                        .favorite
                        .cmp(&left.favorite)
                        .then_with(|| left.name.to_lowercase().cmp(&right.name.to_lowercase()))
                });
                redraw_needed |= self.view_model.saved_ssh_profiles != saved_ssh_profiles;
                self.view_model.saved_ssh_profiles = saved_ssh_profiles;
                let environments = view.catalog.as_ref().map_or_else(Default::default, |c| {
                    c.profiles
                        .iter()
                        .filter_map(|p| {
                            cshell_ui::environment::Environment::from_tags(
                                p.tags.iter().map(String::as_str),
                            )
                            .map(|env| (p.id, env))
                        })
                        .collect()
                });
                redraw_needed |= self.view_model.profile_environments != environments;
                self.view_model.profile_environments = environments;
                if self.view_model.selected_profile.is_some_and(|id| {
                    !self
                        .view_model
                        .saved_ssh_profiles
                        .iter()
                        .any(|p| p.id == id)
                }) {
                    self.view_model.selected_profile = None;
                }
            }
        }
        redraw_needed |= self.poll_primary_terminal(now);
        if self.log_surface.is_some() {
            redraw_needed |= self.cursor_blink.synchronize(None, false, now);
        }
        let current_generation = self
            .terminal_clipboard
            .snapshot
            .as_ref()
            .or_else(|| self.terminal_surface.latest_snapshot())
            .map(|snapshot| snapshot.generation);
        if self.terminal_search_open
            && self.log_surface.is_none()
            && !self.terminal_search_query.is_empty()
            && current_generation != self.terminal_search_requested_generation
        {
            self.schedule_terminal_search(false);
        }
        if self.renderer.is_none()
            && self
                .last_renderer_attempt
                .is_none_or(|attempt| attempt.elapsed() >= std::time::Duration::from_secs(2))
            && let Some(window) = &self.window
        {
            let attempt_now = std::time::Instant::now();
            self.last_renderer_attempt = Some(attempt_now);
            let was_recovering = self.renderer_recovery.is_recovering();
            let prefer_software = self
                .renderer_recovery
                .prefer_software(self.window_e2e.is_some());
            match initialize_renderer(Arc::clone(window), prefer_software) {
                Ok(renderer) => {
                    self.renderer_needs_font_upload = true;
                    if was_recovering && let Some(e2e) = &mut self.window_e2e {
                        e2e.note_renderer_recovered(renderer.is_cpu_adapter());
                    }
                    self.renderer_recovery.note_ready(attempt_now);
                    self.renderer = Some(renderer);
                    redraw_needed = true;
                }
                Err(error) => {
                    self.renderer_recovery.note_recovery_init_failure();
                    tracing::error!(%error, "terminal renderer recovery failed");
                }
            }
        }
        self.refresh_history_drag(self.terminal_selecting);
        redraw_needed |= self.tick_selection_autoscroll();
        if redraw_needed && let Some(window) = &self.window {
            window.request_redraw();
        }
        if self
            .window_e2e
            .as_mut()
            .is_some_and(window_e2e::WindowE2e::should_exit)
        {
            event_loop.exit();
        }
        if self.window_e2e.is_some()
            && let Some(window) = &self.window
        {
            window.request_redraw();
        }
        let poll_interval = if self.view_model.daemon_connected {
            std::time::Duration::from_millis(16)
        } else {
            std::time::Duration::from_millis(100)
        };
        let poll_deadline = now + poll_interval;
        let wake_deadline = self.next_wake_deadline(poll_deadline);
        event_loop.set_control_flow(ControlFlow::WaitUntil(wake_deadline));
    }

    fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        window_id: WindowId,
        event: WindowEvent,
    ) {
        let Some(window) = self.window.as_ref().cloned() else {
            return;
        };
        if window.id() != window_id {
            return;
        }
        // Release local pointer ownership even if a modal or remote mouse
        // handler consumes the event later in this function.
        self.handle_clipboard_lifecycle(&event);
        if !self.window_active
            && matches!(
                &event,
                WindowEvent::KeyboardInput { .. } | WindowEvent::Ime(_)
            )
        {
            return;
        }
        if let WindowEvent::KeyboardInput {
            event,
            is_synthetic,
            ..
        } = &event
            && self.terminal_reconnect.consume_held(
                event.physical_key,
                event.state,
                event.repeat || *is_synthetic,
            )
        {
            window.request_redraw();
            return;
        }
        if let WindowEvent::Ime(Ime::Commit(text)) = &event
            && self.reconnect_from_ime(text)
        {
            window.request_redraw();
            return;
        }
        let ime_target = self.ime_target();
        self.terminal_ime.set_target(ime_target);
        if let WindowEvent::Ime(ime) = &event {
            let (handled, action) = self.terminal_ime.event(ime_target, ime);
            if let Some(action) = action {
                if self.submit_terminal_action(action) {
                    self.cursor_blink.note_activity(std::time::Instant::now());
                } else {
                    self.view_model.input_warning =
                        Some("输入法文字未发送：连接不可用或输入队列已满，请重试。".into());
                }
            }
            if handled {
                window.request_redraw();
                return;
            }
        }
        if let WindowEvent::KeyboardInput {
            event,
            is_synthetic: false,
            ..
        } = &event
            && self.terminal_ime.suppress_key(
                event.physical_key,
                event.state,
                event.logical_key == Key::Named(NamedKey::Process),
                is_terminal_force_interrupt_key(&event.logical_key, self.modifiers),
            )
        {
            window.request_redraw();
            return;
        }
        if let WindowEvent::KeyboardInput {
            event,
            is_synthetic: false,
            ..
        } = &event
        {
            let matching = self.terminal_keyboard_available()
                && !self.egui_context.egui_wants_keyboard_input()
                && matches_terminal_select_all(
                    &event.logical_key,
                    self.modifiers,
                    cfg!(target_os = "macos"),
                );
            if terminal_clipboard::consume_select_all_key(
                &mut self.select_all_key,
                event.physical_key,
                event.state,
                matching,
            ) {
                if event.state == ElementState::Pressed && !event.repeat {
                    self.select_terminal_all();
                }
                window.request_redraw();
                return;
            }
        }
        let modal_input_blocked = (self.profile_panel.is_dialog_open()
            || self.zmodem.blocks_input()
            || (self.keyboard_auth.blocks_input() || jump_reuse_panel::active()))
            || self.tunnel_panel.open
            || self.host_ca_panel.open
            || self.terminal_tools_panel.open
            || self.resources.open
            || self.profile_batch_panel.open
            || self.terminal_policy_panel.open
            || self.workspace_recovery_panel.open
            || self.ssh_provider_panel.open
            || self.host_panel.open
            || self.task_panel.open
            || self.view_model.help_open()
            || self.view_model.confirm_open()
            || self.view_model.tab_navigator.open
            || self.pending_ambiguous_drop.is_some()
            || self.command_center.blocks_input();
        if let Some(sync) = &self.sync_input {
            sync.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .set_modal_blocked(modal_input_blocked);
        }
        if !modal_input_blocked
            && self.pending_paste.is_none()
            && let WindowEvent::KeyboardInput {
                event,
                is_synthetic: false,
                ..
            } = &event
            && (matches!(&event.logical_key,Key::Character(key) if key.eq_ignore_ascii_case("k"))
                || (!self.terminal_search_open
                    && !self.egui_context.egui_wants_keyboard_input()
                    && !self.sync_blocks_input()))
            && self.route_workbench_shortcut(event)
        {
            if let Some(sync) = &self.sync_input {
                sync.lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .set_modal_blocked(true);
            }
            window.request_redraw();
            return;
        }
        if let WindowEvent::KeyboardInput {
            event,
            is_synthetic: false,
            ..
        } = &event
            && (self.view_model.tab_navigator.open || self.tab_navigation_available())
            && workbench_navigation::shortcut(event.state, &event.logical_key, self.modifiers, "p")
        {
            if !event.repeat && !self.view_model.tab_navigator.open {
                self.view_model
                    .tab_navigator
                    .show(self.current_workspace_tab);
                if let Some(sync) = &self.sync_input {
                    sync.lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .set_modal_blocked(true);
                }
            }
            window.request_redraw();
            return;
        }
        if let WindowEvent::KeyboardInput {
            event,
            is_synthetic: false,
            ..
        } = &event
            && self.reconnect_from_key(
                DesktopKeyInput {
                    key: &event.logical_key,
                    text: event.text.as_deref(),
                    pressed: event.state == ElementState::Pressed,
                    repeated: event.repeat,
                },
                event.physical_key,
            )
        {
            window.request_redraw();
            return;
        }
        if !modal_input_blocked
            && matches!(
                &event,
                WindowEvent::MouseInput {
                    state: ElementState::Pressed,
                    button: MouseButton::Left,
                    ..
                }
            )
            && let Some(position) = self.cursor_position
        {
            let scale = window.scale_factor() as f32;
            let point = egui::pos2(position.x as f32 / scale, position.y as f32 / scale);
            self.focus_terminal_at(point);
        }
        // egui translates Ctrl+C/X/V into clipboard commands and Tab into UI
        // navigation. When the terminal owns input, neither may reach egui.
        if let WindowEvent::KeyboardInput {
            event,
            is_synthetic: false,
            ..
        } = &event
        {
            self.release_menu_for_control_key(event.state, &event.logical_key);
        }
        let terminal_key = matches!(&event, WindowEvent::KeyboardInput { event, is_synthetic: false, .. }
            if terminal_key_bypasses_egui(&event.logical_key, self.modifiers,
                self.terminal_keyboard_available(), self.egui_context.egui_wants_keyboard_input()));
        // The transparent CentralPanel is an egui area too. Its generic
        // `consumed` flag cannot decide whether the GPU terminal owns a wheel.
        let terminal_wheel = !self.command_center.blocks_input()
            && matches!(&event, WindowEvent::MouseWheel { .. })
            && self.terminal_wheel_available(window.scale_factor() as f32);
        let terminal_mouse = !self.command_center.blocks_input()
            && matches!(&event, WindowEvent::MouseInput { .. })
            && self.clipboard_pointer_available(window.scale_factor() as f32);
        let terminal_history_key = matches!(&event, WindowEvent::KeyboardInput { event, is_synthetic: false, .. }
            if self.terminal_keyboard_available() && !self.egui_context.egui_wants_keyboard_input()
                && terminal_scrollback::history_shortcut(event, self.modifiers,
                    self.terminal_scrollback || self.terminal_clipboard.snapshot.is_some()).is_some());
        let mut egui_consumed = false;
        match &event {
            WindowEvent::DroppedFile(_) => {
                self.drop_position
                    .capture(|| current_window_logical_cursor(&window));
                window.request_redraw();
            }
            WindowEvent::HoveredFile(_) | WindowEvent::HoveredFileCancelled => {
                window.request_redraw();
            }
            _ => {}
        }
        if !terminal_key
            && !terminal_history_key
            && !terminal_wheel
            && !interaction_regressions::intercepts_native_press(&event, terminal_mouse)
            && let Some(state) = &mut self.egui_state
        {
            let response = state.on_window_event(&window, &event);
            egui_consumed = response.consumed;
            // RedrawRequested is already being serviced. Re-requesting it here
            // creates a WM_PAINT loop that can starve other Windows windows.
            // Further egui frames use the deadline from FullOutput instead.
            if response.repaint && !matches!(event, WindowEvent::RedrawRequested) {
                window.request_redraw();
            }
        }
        if self.terminal_clipboard.menu.is_some()
            && let WindowEvent::KeyboardInput { event, .. } = &event
        {
            if is_terminal_copy_shortcut(event, self.modifiers) {
                self.dismiss_clipboard_menu();
                self.copy_terminal_selection();
            } else if is_terminal_paste_shortcut(event, self.modifiers) {
                self.dismiss_clipboard_menu();
                self.paste_from_clipboard(&window, false);
            } else if event.state == ElementState::Pressed
                && event.logical_key == Key::Named(NamedKey::Escape)
            {
                self.dismiss_clipboard_menu();
            }
            window.request_redraw();
            return;
        }
        if self.command_center.blocks_input()
            && matches!(
                &event,
                WindowEvent::KeyboardInput { .. }
                    | WindowEvent::Ime(_)
                    | WindowEvent::MouseInput { .. }
                    | WindowEvent::MouseWheel { .. }
                    | WindowEvent::CursorMoved { .. }
            )
        {
            window.request_redraw();
            return;
        }
        if !egui_consumed
            && !self.task_panel.open
            && self.pending_paste.is_none()
            && !(self.terminal_tools_panel.open || self.resources.open)
            && !self.profile_batch_panel.open
            && !self.terminal_policy_panel.open
            && !self.workspace_recovery_panel.open
            && !self.view_model.help_open()
            && !self.view_model.confirm_open()
            && !self.view_model.tab_navigator.open
            && matches!(
                event,
                WindowEvent::MouseInput {
                    state: ElementState::Pressed,
                    button: MouseButton::Left | MouseButton::Right | MouseButton::Middle,
                    ..
                } | WindowEvent::MouseWheel { .. }
            )
            && let Some(position) = self.cursor_position
            && !self.focus_split_pane_for_pointer(position, window.scale_factor() as f32)
        {
            window.request_redraw();
            return;
        }
        if let WindowEvent::CursorMoved { position, .. } = &event {
            self.cursor_position = Some(*position);
        }
        if self.route_terminal_zoom(&event, &window) {
            window.request_redraw();
            return;
        }
        if self.route_remote_mouse(&event, &window) {
            window.request_redraw();
            return;
        }
        match event {
            WindowEvent::CloseRequested => {
                if let Some(sync) = &self.sync_input {
                    sync.lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .disarm(cshell_application::SyncInputDisarmReason::Shutdown);
                }
                event_loop.exit();
            }
            WindowEvent::Occluded(occluded) => {
                self.resource_occluded = occluded;
                if occluded {
                    self.resources.suspend();
                }
                window.request_redraw();
            }
            WindowEvent::Resized(size) => {
                if size.width == 0 || size.height == 0 {
                    self.resources.suspend();
                }
                self.clear_clipboard_selection();
                if let Some(e2e) = &mut self.window_e2e {
                    e2e.note_resize(size);
                }
                if let Some(renderer) = &mut self.renderer {
                    renderer.resize(size);
                }
                window.request_redraw();
            }
            WindowEvent::ScaleFactorChanged { .. } => {
                self.clear_clipboard_selection();
                if let Some(renderer) = &mut self.renderer {
                    renderer.resize(window.inner_size());
                }
                window.request_redraw();
            }
            WindowEvent::CursorMoved { position, .. } => {
                self.cursor_position = Some(position);
                if self.terminal_selecting
                    && let Some(point) = self.terminal_point_at(position)
                {
                    self.update_clipboard_selection(point);
                    window.request_redraw();
                }
            }
            WindowEvent::MouseInput {
                state,
                button: MouseButton::Left,
                ..
            } => {
                if state == ElementState::Released {
                    self.finish_clipboard_selection();
                    window.request_redraw();
                } else if terminal_mouse
                    && !egui_consumed
                    && let Some(position) = self.cursor_position
                    && let Some(point) = self.terminal_point_at(position)
                {
                    self.egui_context.memory_mut(|m| {
                        if let Some(id) = m.focused() {
                            m.surrender_focus(id);
                        }
                    });
                    if !self.ctrl_click_terminal_link() {
                        self.begin_clipboard_selection(point);
                    }
                    window.request_redraw();
                }
            }
            WindowEvent::MouseInput {
                state: ElementState::Pressed,
                button,
                ..
            } if terminal_mouse
                && !egui_consumed
                && matches!(button, MouseButton::Right | MouseButton::Middle) =>
            {
                let settings = terminal_clipboard_settings::get();
                if button == MouseButton::Right
                    && (!settings.right_click_paste || self.modifiers.shift_key())
                {
                    if let Some(position) = self.cursor_position {
                        let scale = window.scale_factor() as f32;
                        self.open_clipboard_menu(egui::pos2(
                            position.x as f32 / scale,
                            position.y as f32 / scale,
                        ));
                    }
                } else if (button == MouseButton::Right && settings.right_click_paste)
                    || (button == MouseButton::Middle && settings.middle_click_paste)
                {
                    self.egui_context.memory_mut(|m| {
                        if let Some(id) = m.focused() {
                            m.surrender_focus(id);
                        }
                    });
                    self.paste_from_clipboard(&window, false);
                }
                window.request_redraw();
            }
            WindowEvent::ModifiersChanged(modifiers) => {
                self.modifiers = modifiers.state();
            }
            WindowEvent::Focused(active) => {
                if !active {
                    self.terminal_ime.cancel();
                }
                self.restore_window_focus(active);
                if active {
                    self.key_picker_focus_deferred = false;
                }
                if !active {
                    self.release_remote_mouse();
                    self.terminal_selecting = false;
                    self.terminal_clipboard.menu = None;
                    if let Some(sync) = &self.sync_input {
                        sync.lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .focus_lost(self.current_workspace_tab);
                    }
                    self.pending_paste = None;
                    self.profile_panel.clear_secrets();
                    self.zmodem.clear_secrets();
                    if self.profile_panel.owns_native_key_picker() {
                        // An explicitly opened picker belongs to this workflow.
                        // Focus changes clear transient inputs, not the unlocked Vault.
                        self.key_picker_focus_deferred = true;
                    }
                    window.request_redraw();
                }
                if self.cursor_blink.set_window_active(
                    active && self.view_model.daemon_connected,
                    std::time::Instant::now(),
                ) {
                    window.request_redraw();
                }
            }
            WindowEvent::KeyboardInput {
                event,
                is_synthetic: false,
                ..
            } if event.state == ElementState::Pressed
                && self.modifiers.control_key()
                && self.modifiers.shift_key()
                && event.logical_key == Key::Named(NamedKey::Escape) =>
            {
                if let Some(sync) = &self.sync_input {
                    sync.lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .disarm(cshell_application::SyncInputDisarmReason::User);
                }
                self.pending_paste = None;
                window.request_redraw();
            }
            WindowEvent::KeyboardInput {
                event,
                is_synthetic: false,
                ..
            } if !self.view_model.help_open()
                && !self.view_model.confirm_open()
                && !self.view_model.tab_navigator.open
                && !(self.profile_panel.is_dialog_open()
                    || self.zmodem.blocks_input()
                    || (self.keyboard_auth.blocks_input() || jump_reuse_panel::active()))
                && !self.tunnel_panel.open
                && !self.host_ca_panel.open
                && !(self.terminal_tools_panel.open || self.resources.open)
                && !self.profile_batch_panel.open
                && !self.terminal_policy_panel.open
                && !self.workspace_recovery_panel.open
                && !self.ssh_provider_panel.open
                && self.pending_paste.is_none()
                && !(self.terminal_tools_panel.open || self.resources.open)
                && !self.profile_batch_panel.open
                && !self.terminal_policy_panel.open
                && !self.workspace_recovery_panel.open
                && !self.sync_blocks_input()
                && !self.egui_context.egui_wants_keyboard_input()
                && command_center::uses_default_search(&self.view_model)
                && is_terminal_search_shortcut(&event, self.modifiers) =>
            {
                self.open_terminal_search();
                window.request_redraw();
            }
            WindowEvent::KeyboardInput {
                event,
                is_synthetic: false,
                ..
            } if self.terminal_search_open
                && !self.view_model.help_open()
                && !self.view_model.confirm_open()
                && !self.view_model.tab_navigator.open
                && event.state == ElementState::Pressed
                && event.logical_key == Key::Named(NamedKey::Escape) =>
            {
                self.close_terminal_search();
                window.request_redraw();
            }
            WindowEvent::KeyboardInput {
                event,
                is_synthetic: false,
                ..
            } if !egui_consumed
                && self.terminal_keyboard_available()
                && terminal_scrollback::history_shortcut(
                    &event,
                    self.modifiers,
                    self.terminal_scrollback || self.terminal_clipboard.snapshot.is_some(),
                )
                .is_some() =>
            {
                match terminal_scrollback::history_shortcut(
                    &event,
                    self.modifiers,
                    self.terminal_scrollback || self.terminal_clipboard.snapshot.is_some(),
                ) {
                    Some(0) => self.return_to_live_terminal(),
                    Some(direction) => self.scroll_terminal_history(
                        direction * i32::from(self.viewport_rows.saturating_sub(1).max(1)),
                    ),
                    None => {}
                }
                window.request_redraw();
            }
            WindowEvent::KeyboardInput {
                event,
                is_synthetic: false,
                ..
            } if !egui_consumed
                && !self.terminal_search_open
                && (self.log_surface.is_none() || self.terminal_scrollback)
                && self.pending_paste.is_none()
                && !(self.terminal_tools_panel.open || self.resources.open)
                && !self.profile_batch_panel.open
                && !self.terminal_policy_panel.open
                && !self.workspace_recovery_panel.open
                && !self.sync_blocks_input()
                && !(self.profile_panel.is_dialog_open()
                    || self.zmodem.blocks_input()
                    || (self.keyboard_auth.blocks_input() || jump_reuse_panel::active()))
                && !self.tunnel_panel.open
                && !self.host_ca_panel.open
                && !(self.terminal_tools_panel.open || self.resources.open)
                && !self.profile_batch_panel.open
                && !self.terminal_policy_panel.open
                && !self.workspace_recovery_panel.open
                && !self.ssh_provider_panel.open
                && !self.view_model.help_open()
                && !self.view_model.confirm_open()
                && !self.view_model.tab_navigator.open =>
            {
                if event.state == ElementState::Pressed
                    && event.logical_key == Key::Named(NamedKey::Escape)
                    && self.modifiers.is_empty()
                    && self.terminal_decorations.selection.is_some()
                {
                    self.clear_clipboard_selection();
                    self.return_to_live_terminal();
                    window.request_redraw();
                    return;
                }
                if is_terminal_copy_shortcut(&event, self.modifiers) {
                    self.copy_terminal_selection();
                    window.request_redraw();
                    return;
                }
                if is_terminal_paste_shortcut(&event, self.modifiers) {
                    self.paste_from_clipboard(&window, false);
                    return;
                }
                let terminal_modes = self
                    .terminal_surface
                    .latest_snapshot()
                    .map_or_else(cshell_terminal::TerminalModes::default, |snapshot| {
                        snapshot.terminal_modes
                    });
                let broadcast = self.sync_input.as_ref().is_some_and(|sync| {
                    sync.lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .is_realtime()
                });
                if let Some(action) =
                    terminal_key_action(&event, self.modifiers, terminal_modes, broadcast)
                    && let Some(session) = self.active_terminal_session_id()
                {
                    let accepted = if matches!(
                        action,
                        InputAction::Control(cshell_domain::ControlAction::Interrupt)
                    ) {
                        self.send_current_terminal_interrupt(session)
                    } else {
                        self.submit_terminal_action(action)
                    };
                    if accepted {
                        if self.cursor_blink.note_activity(std::time::Instant::now()) {
                            window.request_redraw();
                        }
                    } else {
                        self.view_model.input_warning =
                            Some("终端输入未发送：连接不可用或输入队列繁忙，请重试。".into());
                        tracing::warn!("terminal input was not accepted by the daemon client");
                    }
                }
            }
            WindowEvent::MouseWheel { delta, .. } => {
                if terminal_wheel {
                    self.handle_terminal_wheel(delta);
                }
                window.request_redraw();
            }
            WindowEvent::RedrawRequested => {
                if let Some(e2e) = &mut self.window_e2e {
                    e2e.note_redraw(self.log_surface.is_some(), self.renderer.is_some());
                }
                let size = window.inner_size();
                if size.width == 0 || size.height == 0 || window.is_minimized() == Some(true) {
                    return;
                }
                let Some(egui_state) = &mut self.egui_state else {
                    return;
                };
                let raw_input = egui_state.take_egui_input(&window);
                let drag_pointer = self.drop_position.take_for_frame(
                    !raw_input.dropped_files.is_empty(),
                    !raw_input.hovered_files.is_empty(),
                    || current_window_logical_cursor(&window),
                );
                let mut terminal_rect = egui::Rect::NOTHING;
                let scrollbar_state = self
                    .log_surface
                    .as_ref()
                    .and_then(|surface| surface.scrollbar_state(self.viewport_rows.max(1)));
                let mut scrollbar_action = None;
                let mut return_to_live = false;
                self.refresh_terminal_reading();
                self.terminal_ui_regions.clear();
                let context = self.egui_context.clone();
                let mut search_changed = false;
                let mut search_navigation = 0_i8;
                let mut close_search = false;
                let mut confirm_paste = false;
                let mut cancel_paste = false;
                let mut profile_command = None;
                let mut clipboard_command = None;
                let mut clipboard_action = None;
                let mut pending_local_drop: Option<PendingLocalDrop> = None;
                let sftp_session = self.active_terminal_session_id();
                let tunnel_profile = sftp_session
                    .and_then(|session| self.daemon.as_ref()?.session_profile(session))
                    .zip(self.profiles.as_ref().and_then(|p| p.catalog_revision()));
                let selected_before_draw = self.view_model.selected;
                let tab_before_draw = self.view_model.selected_tab;
                let mut return_auxiliary_focus = false;
                self.refresh_ssh_controls();
                let full_output = context.run_ui(raw_input, |ui| {
                    terminal_appearance::set_font(
                        ui.ctx(),
                        self.view_model
                            .terminal_font_pixels
                            .unwrap_or(cshell_domain::DEFAULT_TERMINAL_FONT_PIXELS),
                    );
                    self.view_model.task_view = self.task_panel.open;
                    self.view_model.layout_paused = self
                        .workspace_connection
                        .as_ref()
                        .is_some_and(|c| c.view().paused);
                    self.view_model.can_sftp = self.sftp_profile_for_open().is_some();
                    self.view_model.terminal_zoom_pixels = self.terminal_mouse.zoom;
                    cshell_ui::draw_workbench_chrome(ui, &mut self.view_model);
                    self.draw_connection_diagnostics(ui);
                    let resource_session = sftp_session
                        .filter(|id| self.view_model.reusable_ssh_sessions.contains(id));
                    let resource_target = resource_session.and_then(|id| self.ssh_targets.get(&id));
                    self.resources.bind_transport(
                        resource_session,
                        resource_target.map(|target| target.transport_generation),
                    );
                    let resource_label = self
                        .resources
                        .open
                        .then(|| {
                            resource_session
                                .and_then(|id| self.ssh_route_for_tab(id))
                                .map(str::to_owned)
                        })
                        .flatten();
                    return_auxiliary_focus |= self.resources.draw(
                        ui.ctx(),
                        self.daemon_config
                            .as_ref()
                            .or(self.workspace_config.as_ref()),
                        resource_session,
                        resource_label.as_deref(),
                        !self.resource_occluded && window.is_minimized() != Some(true),
                    );
                    self.terminal_mouse.zoom = self.view_model.terminal_zoom_pixels;
                    if let Some(hosts) = &self.host_groups {
                        self.host_panel.draw(ui.ctx(), hosts, &hosts.view());
                    }
                    if let Some(sync) = self.sync_input.clone() {
                        let mut sync = sync
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        sync.set_modal_blocked(
                            (self.profile_panel.is_dialog_open()
                                || self.zmodem.blocks_input()
                                || (self.keyboard_auth.blocks_input()
                                    || jump_reuse_panel::active()))
                                || self.tunnel_panel.open
                                || self.host_ca_panel.open
                                || self.terminal_tools_panel.open
                                || self.resources.open
                                || self.profile_batch_panel.open
                                || self.terminal_policy_panel.open
                                || self.workspace_recovery_panel.open
                                || self.ssh_provider_panel.open
                                || self.host_panel.open
                                || self.task_panel.open
                                || self.view_model.help_open()
                                || self.view_model.confirm_open()
                                || self.view_model.tab_navigator.open
                                || self.command_center.blocks_input(),
                        );
                        let search_requested = sync.draw(
                            ui,
                            self.workspace.window_id,
                            self.workspace.focused_group(),
                            self.current_workspace_tab,
                            self.terminal_search_open,
                        );
                        if search_requested {
                            if self.terminal_search_open {
                                self.close_terminal_search();
                            } else {
                                self.open_terminal_search();
                            }
                        }
                        return_auxiliary_focus |= sync.take_focus_return();
                        if let Some((definition, selection)) =
                            sync.take_task_draft(self.workspace.window_id)
                        {
                            if self.tasks.is_some() {
                                self.pending_paste = None;
                                self.task_panel.use_template(definition, selection);
                            } else {
                                sync.status =
                                    "任务服务不可用，请恢复 daemon 连接后重新打开模板".into();
                            }
                        }
                    }
                    if self.terminal_search_open
                        && !self.task_panel.open
                        && !self.tunnel_panel.open
                        && !self.host_ca_panel.open
                        && !(self.terminal_tools_panel.open || self.resources.open)
                        && !self.profile_batch_panel.open
                        && !self.terminal_policy_panel.open
                        && !self.workspace_recovery_panel.open
                        && !self.ssh_provider_panel.open
                        && !self.view_model.help_open()
                        && !self.view_model.confirm_open()
                        && !self.view_model.tab_navigator.open
                    {
                        egui::Panel::bottom("terminal-search-dock")
                            .exact_size(104.0)
                            .frame(cshell_ui::form::utility_bar())
                            .show(ui, |ui| {
                                ui.horizontal_wrapped(|ui| {
                                    let response = ui.add(
                                        egui::TextEdit::singleline(&mut self.terminal_search_query)
                                            .desired_width(
                                                (ui.available_width() - 260.0).clamp(80.0, 450.0),
                                            )
                                            .char_limit(MAX_TERMINAL_SEARCH_QUERY_BYTES)
                                            .hint_text("查找当前终端内容"),
                                    );
                                    if self.terminal_search_focus_requested {
                                        response.request_focus();
                                        self.terminal_search_focus_requested = false;
                                    }
                                    if response.changed() {
                                        truncate_utf8_bytes(
                                            &mut self.terminal_search_query,
                                            MAX_TERMINAL_SEARCH_QUERY_BYTES,
                                        );
                                        search_changed = true;
                                    }
                                    if ui.button("上一个").clicked() {
                                        search_navigation = -1;
                                    }
                                    if ui.button("下一个").clicked() {
                                        search_navigation = 1;
                                    }
                                    if ui
                                        .button("收起查找")
                                        .on_hover_text("Esc：返回终端")
                                        .clicked()
                                    {
                                        close_search = true;
                                    }
                                });
                                ui.horizontal_wrapped(|ui| {
                                    search_changed |= ui
                                        .checkbox(
                                            &mut self.terminal_search_options.case_sensitive,
                                            "区分大小写",
                                        )
                                        .changed();
                                    search_changed |= ui
                                        .checkbox(
                                            &mut self.terminal_search_options.whole_word,
                                            "全词匹配",
                                        )
                                        .changed();
                                    search_changed |= ui
                                        .checkbox(
                                            &mut self.terminal_search_options.regex,
                                            "正则表达式",
                                        )
                                        .changed();
                                    if let Some(matched) = &self.log_decorations.active_search_match
                                    {
                                        ui.label(format!("line {}", matched.line_id));
                                    } else {
                                        let count = self.terminal_decorations.search.matches.len();
                                        let active = self
                                            .terminal_decorations
                                            .active_search_match
                                            .map_or(0, |index| index + 1);
                                        ui.label(format!("{active}/{count}"));
                                    }
                                });
                                if let Some(error) = &self.terminal_search_error {
                                    ui.add(
                                        egui::Label::new(
                                            egui::RichText::new(error)
                                                .color(cshell_ui::theme::DANGER),
                                        )
                                        .truncate(),
                                    )
                                    .on_hover_text(error);
                                }
                                if ui.input(|input| input.key_pressed(egui::Key::Enter)) {
                                    search_navigation = if ui.input(|input| input.modifiers.shift) {
                                        -1
                                    } else {
                                        1
                                    };
                                }
                            });
                    }
                    self.terminal_tools_panel
                        .draw_command_dock(ui, sftp_session);
                    if self.task_panel.open
                        && let Some(tasks) = &self.tasks
                    {
                        ui.ctx()
                            .request_repaint_after(std::time::Duration::from_millis(200));
                        let hosts = self.host_groups.as_ref().map(|hosts| hosts.view());
                        terminal_rect =
                            self.task_panel
                                .draw(ui, tasks, &tasks.view(), hosts.as_ref());
                    } else {
                        terminal_rect = cshell_ui::draw_workbench_content(ui, &mut self.view_model);
                    }
                    let pane = self
                        .view_model
                        .pane_views
                        .iter()
                        .find(|p| p.tab_id == self.current_workspace_tab)
                        .map_or(terminal_rect, |p| p.rect);
                    return_to_live = self.draw_terminal_return_button(ui, pane);
                    if let Some(sync) = &self.sync_input {
                        let sync = sync
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        for pane in &self.view_model.pane_views {
                            if pane.tab_id.is_some_and(|tab| sync.targeted(tab)) {
                                ui.painter().rect_stroke(
                                    pane.rect.shrink(1.0),
                                    0.0,
                                    egui::Stroke::new(2.0, cshell_ui::theme::WARNING),
                                    egui::StrokeKind::Inside,
                                );
                            }
                        }
                    }
                    profile_command = self.profile_panel.draw(ui.ctx());
                    let (hovered_files, dropped_files) = ui.ctx().input(|input| {
                        (
                            input.raw.hovered_files.clone(),
                            input.raw.dropped_files.clone(),
                        )
                    });
                    #[cfg(windows)]
                    if !hovered_files.is_empty() {
                        ui.ctx()
                            .request_repaint_after(std::time::Duration::from_millis(33));
                    }
                    let drop_blocked = self.profile_panel.is_dialog_open()
                        || (self.keyboard_auth.blocks_input() || jump_reuse_panel::active())
                        || self.zmodem.blocks_input()
                        || self.task_panel.open
                        || self.host_panel.open
                        || self.pending_paste.is_some()
                        || self.pending_ambiguous_drop.is_some()
                        || self.command_center.blocks_input()
                        || self.view_model.help_open()
                        || self.view_model.confirm_open()
                        || self.view_model.tab_navigator.open;
                    match resolve_trusted_drop_pane(drag_pointer, &self.view_model.pane_views) {
                        DropTargetResolution::Pane {
                            rect: drop_rect,
                            tab_id: drop_tab,
                        } => {
                            if let Some(local_tab) =
                                drop_tab.filter(|tab| !self.is_ssh_workspace_tab(*tab))
                            {
                                let over = drag_pointer.is_some_and(|p| {
                                    drop_rect.contains(p)
                                        && ui.ctx().layer_id_at(p) == Some(ui.layer_id())
                                });
                                let (dialect, wsl_distro) =
                                    self.local_shell_dialect_and_distro_for_tab(Some(local_tab));
                                let switch_blocked = Some(local_tab) != self.current_workspace_tab
                                    && (self.view_model.layout_paused
                                        || self.workspace.pending_launch.is_some());
                                let ready = self.tab_running_session(local_tab).is_some()
                                    && !self.view_model.ssh_control_busy;
                                if !hovered_files.is_empty() && over {
                                    local_drop::draw_local_drop_overlay(
                                        ui,
                                        drop_rect,
                                        dialect,
                                        &hovered_files,
                                        ready,
                                        drop_blocked,
                                        switch_blocked,
                                    );
                                }
                                if !dropped_files.is_empty() && over {
                                    let paths = dropped_files
                                        .iter()
                                        .map(|file| file.path().to_path_buf())
                                        .collect();
                                    pending_local_drop = Some(PendingLocalDrop {
                                        tab: Some(local_tab),
                                        dialect,
                                        wsl_distro,
                                        paths,
                                        blocked: drop_blocked,
                                    });
                                }
                            } else {
                                let (drop_source, verification, drop_route) =
                                    self.ssh_drop_target_info(drop_tab, sftp_session);
                                self.terminal_upload.drop_target_with_pointer(
                                    ui,
                                    drop_rect,
                                    drop_source.map(|id| (id, drop_route.as_deref())),
                                    self.daemon_config
                                        .as_ref()
                                        .or(self.workspace_config.as_ref()),
                                    drop_blocked,
                                    verification,
                                    drag_pointer,
                                );
                            }
                        }
                        DropTargetResolution::OutsidePanes => {
                            // Trusted pointer landed on sidebar/toolbar/chrome; never route to any pane.
                        }
                        DropTargetResolution::UnknownLocation => {
                            // Native drag coordinates are unavailable (e.g. macOS/Linux).
                            // Never guess a focused SSH pane: require explicit target selection or cancel.
                            if !hovered_files.is_empty() && !drop_blocked {
                                local_drop::draw_ambiguous_drop_hover_notice(
                                    ui,
                                    terminal_rect,
                                    &hovered_files,
                                );
                            }
                            if !dropped_files.is_empty() {
                                if drop_blocked {
                                    self.view_model.input_warning =
                                        Some("请先关闭当前打开的对话框或面板，再拖入文件".into());
                                } else {
                                    let paths: Vec<std::path::PathBuf> = dropped_files
                                        .iter()
                                        .map(|file| file.path().to_path_buf())
                                        .collect();
                                    if !paths.is_empty() {
                                        self.pending_ambiguous_drop =
                                            Some(PendingAmbiguousDrop { paths });
                                    }
                                }
                            }
                        }
                    }
                    if let Some(pending) = self.pending_ambiguous_drop.take() {
                        let mut keep = true;
                        let mut chosen_local = None;
                        let mut chosen_ssh = None;
                        if ui.ctx().input(|input| input.key_pressed(egui::Key::Escape)) {
                            keep = false;
                        }
                        let mut open = keep;
                        if keep {
                            egui::Window::new("选择文件拖放目标")
                                .collapsible(false)
                                .resizable(false)
                                .anchor(egui::Align2::CENTER_CENTER, egui::vec2(0.0, 0.0))
                                .open(&mut open)
                                .show(ui.ctx(), |ui| {
                                    ui.set_min_width(360.0);
                                    ui.label("当前系统未提供拖放落点坐标，为避免误发到错误终端或侧栏，请明确选择目标面板或取消：");
                                    if let Some(summary) = local_drop::summarize_paths(&pending.paths) {
                                        ui.weak(format!("待处理内容（{} 项）：{summary}", pending.paths.len()));
                                    }
                                    ui.separator();
                                    let mut has_target = false;
                                    for pane in &self.view_model.pane_views {
                                        let Some(tab) = pane.tab_id else {
                                            continue;
                                        };
                                        has_target = true;
                                        let title = self
                                            .workspace
                                            .document
                                            .bindings
                                            .iter()
                                            .find(|b| b.tab_id == tab)
                                            .map_or("终端", |b| b.title.as_str());
                                        let focused_suffix = if Some(tab) == self.current_workspace_tab {
                                            "（当前聚焦）"
                                        } else {
                                            ""
                                        };
                                        if self.is_ssh_workspace_tab(tab) {
                                            let (drop_source, verification, drop_route) =
                                                self.ssh_drop_target_info(Some(tab), sftp_session);
                                            let route_label = drop_route.as_deref().unwrap_or("SSH");
                                            let enabled = drop_source.is_some();
                                            let label = format!(
                                                "上传文件到 SSH：{title}{focused_suffix} [{route_label}]"
                                            );
                                            if ui.add_enabled(enabled, egui::Button::new(label)).clicked() {
                                                chosen_ssh = Some((drop_source, verification, drop_route));
                                                keep = false;
                                            }
                                        } else {
                                            let (dialect, wsl_distro) =
                                                self.local_shell_dialect_and_distro_for_tab(Some(tab));
                                            let switch_blocked = Some(tab) != self.current_workspace_tab
                                                && (self.view_model.layout_paused
                                                    || self.workspace.pending_launch.is_some());
                                            let ready = self.tab_running_session(tab).is_some()
                                                && !self.view_model.ssh_control_busy
                                                && !switch_blocked;
                                            let label = format!(
                                                "插入路径到本地终端：{title}{focused_suffix} [{}]",
                                                dialect.label()
                                            );
                                            if ui.add_enabled(ready, egui::Button::new(label)).clicked() {
                                                chosen_local = Some((tab, dialect, wsl_distro));
                                                keep = false;
                                            }
                                        }
                                    }
                                    if !has_target {
                                        ui.weak("当前窗口没有可接收拖放的运行中终端面板。");
                                    }
                                    ui.separator();
                                    if ui.button("取消").clicked() {
                                        keep = false;
                                    }
                                });
                        }
                        if let Some((tab, dialect, wsl_distro)) = chosen_local {
                            pending_local_drop = Some(PendingLocalDrop {
                                tab: Some(tab),
                                dialect,
                                wsl_distro,
                                paths: pending.paths,
                                blocked: false,
                            });
                        } else if let Some((drop_source, verification, drop_route)) = chosen_ssh {
                            self.terminal_upload.submit_paths(
                                &pending.paths,
                                drop_source.map(|id| (id, drop_route.as_deref())),
                                self.daemon_config
                                    .as_ref()
                                    .or(self.workspace_config.as_ref()),
                                false,
                                verification,
                            );
                        } else if keep && open {
                            self.pending_ambiguous_drop = Some(pending);
                        }
                    }
                    self.terminal_upload.draw(ui.ctx());
                    if let Some((source, task)) = self.terminal_upload.take_open_directory() {
                        self.open_uploaded_directory(source, task);
                    }
                    if self.key_picker_focus_deferred
                        && (!self.profile_panel.owns_native_key_picker()
                            || !managed_keys_panel::picker_is_foreground())
                    {
                        self.key_picker_focus_deferred = false;
                    }
                    let owned: Vec<_> = self
                        .workspace
                        .sessions
                        .iter()
                        .filter(|(tab, _)| {
                            self.workspace.window_of_tab(**tab) == Some(self.workspace.window_id)
                        })
                        .map(|(_, session)| session.as_uuid().as_bytes().to_vec())
                        .chain(
                            self.daemon
                                .as_ref()
                                .and_then(|d| d.view().session_id)
                                .map(|s| s.as_uuid().as_bytes().to_vec()),
                        )
                        .collect();
                    let catalog = self.profiles.as_ref().and_then(|p| p.view().catalog);
                    if let Some(profiles) = &self.profiles {
                        self.zmodem.sync_security(&profiles.view());
                    }
                    self.zmodem.sync_display(
                        self.view_model
                            .terminal_font_pixels
                            .unwrap_or(cshell_domain::DEFAULT_TERMINAL_FONT_PIXELS),
                    );
                    self.zmodem
                        .sync_layout(cshell_ui::workbench_layout::Layout::capture(
                            &self.view_model,
                        ));
                    self.zmodem.draw(ui.ctx(), catalog.as_ref(), &owned);
                    if self.zmodem.take_keyboard_settings_request() {
                        self.command_center.show_settings();
                    }
                    if let Some(pixels) = self.zmodem.take_display_request() {
                        self.view_model.terminal_font_pixels = Some(pixels);
                    }
                    if let Some(layout) = self.zmodem.take_layout_request() {
                        layout.apply(&mut self.view_model);
                    }
                    if let Some(request) = self.zmodem.take_security_request() {
                        profile_command =
                            Some(profile_connection::ProfileClientCommand::Vault(request));
                    }

                    let recovery_profiles =
                        self.profiles.as_ref().map(DesktopProfileConnection::view);
                    self.workspace_recovery_panel.draw(
                        ui.ctx(),
                        self.workspace_connection.as_deref(),
                        &self.workspace.document,
                        &self.workspace.sessions,
                        recovery_profiles.as_ref(),
                    );
                    let profile_view = self.profiles.as_ref().map(DesktopProfileConnection::view);
                    let tools_profile =
                        sftp_session.and_then(|id| self.daemon.as_ref()?.session_profile(id));
                    self.terminal_policy_panel.draw(
                        ui.ctx(),
                        profile_view.as_ref(),
                        tools_profile,
                        self.current_workspace_tab,
                        sftp_session,
                    );
                    if self.profile_batch_panel.draw(
                        ui.ctx(),
                        self.daemon_config
                            .as_ref()
                            .or(self.workspace_config.as_ref()),
                        profile_view.as_ref(),
                        tools_profile,
                    ) {
                        profile_command = Some(profile_connection::ProfileClientCommand::Refresh);
                    }
                    if let Some(command) = self.terminal_tools_panel.draw(
                        ui.ctx(),
                        sftp_session,
                        tools_profile,
                        profile_view.as_ref(),
                    ) {
                        profile_command = Some(command);
                    }
                    if let Some(policy) = &mut self.clipboard_policy {
                        policy.draw(ui.ctx());
                    }
                    if let Some(clipboard) = &self.clipboard {
                        let title = self
                            .view_model
                            .sessions
                            .iter()
                            .find(|session| Some(session.id) == sftp_session)
                            .map(|session| session.title.as_str())
                            .unwrap_or("SSH");
                        clipboard_command =
                            clipboard.draw(ui.ctx(), sftp_session, self.window_active, title);
                    }
                    self.tunnel_panel.draw(
                        ui.ctx(),
                        sftp_session,
                        self.workspace_config.as_ref(),
                        tunnel_profile,
                    );
                    self.ssh_provider_panel
                        .draw(ui.ctx(), self.workspace_config.as_ref());
                    self.host_ca_panel
                        .draw(ui.ctx(), self.workspace_config.as_ref());
                    if !self.task_panel.open
                        && let Some(state) = scrollbar_state
                    {
                        scrollbar_action =
                            self.draw_terminal_history_scrollbar(ui, &mut terminal_rect, state);
                    }
                    if self.log_surface.is_none()
                        && !self.task_panel.open
                        && !self.tunnel_panel.open
                        && !self.host_ca_panel.open
                        && !(self.terminal_tools_panel.open || self.resources.open)
                        && !self.profile_batch_panel.open
                        && !self.terminal_policy_panel.open
                        && !self.workspace_recovery_panel.open
                        && !self.ssh_provider_panel.open
                        && !self.view_model.help_open()
                        && !self.view_model.confirm_open()
                        && !self.view_model.tab_navigator.open
                    {
                        self.terminal_accessibility.publish(
                            ui.ctx(),
                            terminal_rect,
                            sftp_session,
                            self.terminal_surface.latest_snapshot().map(AsRef::as_ref),
                            self.terminal_decorations.selection,
                            std::time::Instant::now(),
                        );
                    }
                    if let Some(pending) = &self.pending_paste
                        && !self.view_model.help_open()
                        && !self.view_model.confirm_open()
                        && !self.view_model.tab_navigator.open
                        && let Some(tab) = self.current_workspace_tab
                    {
                        let endpoint = self
                            .workspace
                            .document
                            .bindings
                            .iter()
                            .find(|b| b.tab_id == tab)
                            .and_then(|b| b.profile_id)
                            .and_then(|id| {
                                self.view_model
                                    .saved_ssh_profiles
                                    .iter()
                                    .find(|p| p.id == id)
                            })
                            .map(|p| p.target.as_str());
                        match self.terminal_clipboard.review.show(
                            ui.ctx(),
                            self.workspace.window_id,
                            tab,
                            pending.session_id,
                            &pending.session_title,
                            endpoint,
                            self.view_model.ssh_tab_states.contains_key(&tab),
                            &pending.text,
                        ) {
                            sync_input::compose::PasteReviewDecision::Cancel => cancel_paste = true,
                            sync_input::compose::PasteReviewDecision::Send => confirm_paste = true,
                            _ => {}
                        }
                    }
                    clipboard_action = self.draw_clipboard_ui(ui.ctx());
                    self.keyboard_auth.draw(ui.ctx());
                    jump_reuse_panel::draw(ui.ctx());
                    if (self.keyboard_auth.blocks_input() || jump_reuse_panel::active())
                        || jump_reuse_panel::active()
                        || self.profile_panel.is_dialog_open()
                        || self.pending_paste.is_some()
                    {
                        self.command_center.suspend();
                    } else {
                        if self.command_center.open {
                            self.command_center.quick = self
                                .sync_input
                                .as_ref()
                                .map(|s| {
                                    s.lock()
                                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                                        .palette_commands()
                                })
                                .unwrap_or_default();
                        }
                        self.command_center.draw(ui.ctx(), &mut self.view_model);
                    }
                    self.terminal_ime.set_target(self.ime_target());
                    self.terminal_ime.paint(
                        ui.ctx(),
                        self.ime_rect(terminal_rect, ui.ctx().pixels_per_point()),
                        terminal_rect,
                    );
                });
                if let Some(text) = self.terminal_tools_panel.take_command_load() {
                    let loaded = self.sync_input.as_ref().is_some_and(|sync| {
                        sync.lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .load_history_command(
                                self.workspace.window_id,
                                self.current_workspace_tab,
                                text,
                            )
                    });
                    if !loaded {
                        self.view_model.input_warning =
                            Some("命令栏已有草稿或当前会话不可用；请先处理草稿后再载入。".into());
                    }
                }
                if let Some(line) = self.terminal_tools_panel.take_command_jump() {
                    self.jump_to_command(line);
                }
                self.return_focus_from_tab_navigation();
                let layout = cshell_ui::workbench_layout::Layout::capture(&self.view_model);
                if self.saved_workbench_layout.as_ref() != Some(&layout)
                    && !context.input(|i| i.pointer.any_down())
                {
                    self.saved_workbench_layout = Some(layout.clone());
                    if let Some(path) = &self.workbench_settings_path
                        && let Err(error) = workbench_settings::save(path, &layout)
                    {
                        self.view_model.input_warning =
                            Some(format!("无法保存工作台布局：{error}"));
                    }
                }
                if return_auxiliary_focus && self.terminal_keyboard_available() {
                    self.egui_context.memory_mut(|m| {
                        if let Some(id) = m.focused() {
                            m.surrender_focus(id);
                        }
                    });
                }
                if self
                    .workspace_connection
                    .as_ref()
                    .is_some_and(|c| c.view().paused)
                {
                    self.view_model.selected_tab = tab_before_draw;
                    self.view_model.selected = selected_before_draw;
                }
                if !self
                    .workspace_connection
                    .as_ref()
                    .is_some_and(|c| c.view().paused)
                    && self.view_model.selected_tab != tab_before_draw
                    && let Some(tab) = self.view_model.selected_tab
                {
                    self.activate_workspace_tab(tab);
                } else if self.view_model.selected != selected_before_draw
                    && let Some(id) = self.view_model.selected
                {
                    if self.workspace.pending_launch.is_some()
                        || self
                            .workspace_connection
                            .as_ref()
                            .is_some_and(|c| c.view().paused)
                    {
                        self.view_model.selected = selected_before_draw;
                    } else {
                        let existing = self
                            .workspace
                            .sessions
                            .iter()
                            .find(|(tab, value)| {
                                **value == id
                                    && self.workspace.window_of_tab(**tab)
                                        == Some(self.workspace.window_id)
                            })
                            .map(|(tab, _)| *tab);
                        let tab = existing.or_else(|| {
                            let summary = self
                                .daemon
                                .as_ref()?
                                .view()
                                .sessions?
                                .into_iter()
                                .find(|s| s.session_id == id.as_uuid().as_bytes())?;
                            let profile = summary
                                .profile_id
                                .as_deref()
                                .and_then(|b| <[u8; 16]>::try_from(b).ok())
                                .map(cshell_domain::ProfileId::from_bytes);
                            let tab = self.workspace.add(profile, summary.title)?;
                            self.workspace.sessions.insert(tab, id);
                            Some(tab)
                        });
                        if let Some(tab) = tab {
                            self.activate_workspace_tab(tab);
                        }
                    }
                }
                if self.view_model.help_open() {
                    self.terminal_selecting = false;
                    self.terminal_click = TerminalClickState::default();
                    if self.terminal_decorations.selection.is_some()
                        || self.terminal_clipboard.all.is_some()
                    {
                        self.clear_clipboard_selection();
                    }
                    self.terminal_clipboard = terminal_clipboard::State::default();
                }
                let paused = self
                    .workspace_connection
                    .as_ref()
                    .is_some_and(|c| c.view().paused);
                let menu = self.view_model.menu_command.take().filter(|command| {
                    !paused
                        || !matches!(
                            command,
                            WorkbenchMenuCommand::NewWorkspaceTab
                                | WorkbenchMenuCommand::NewWorkspaceTabInGroup(_)
                                | WorkbenchMenuCommand::OpenLocalShellIndex(_)
                                | WorkbenchMenuCommand::OpenLocalShellInGroup(..)
                                | WorkbenchMenuCommand::CloneWorkspaceSession(_)
                                | WorkbenchMenuCommand::CloneSshChannel(_)
                                | WorkbenchMenuCommand::NewWorkspaceWindow
                                | WorkbenchMenuCommand::MoveTabToWindow(..)
                                | WorkbenchMenuCommand::OpenWorkspaceTab(_)
                                | WorkbenchMenuCommand::CloseWorkspaceTab(_)
                                | WorkbenchMenuCommand::CloseWorkspaceTabs(_)
                                | WorkbenchMenuCommand::ConfirmCloseWorkspaceTabs(_)
                                | WorkbenchMenuCommand::MoveWorkspaceTab(..)
                                | WorkbenchMenuCommand::MoveTabToGroup(..)
                                | WorkbenchMenuCommand::SplitWorkspace(_)
                                | WorkbenchMenuCommand::ResizeSplit(..)
                                | WorkbenchMenuCommand::ReconnectNewShell
                                | WorkbenchMenuCommand::OpenSavedProfile(_)
                                | WorkbenchMenuCommand::OpenSavedProfileInGroup(..)
                                | WorkbenchMenuCommand::DetachWorkspaceGroup
                                | WorkbenchMenuCommand::CloseView
                        )
                });
                match menu {
                    Some(WorkbenchMenuCommand::CommandCenter) => {
                        self.release_remote_mouse();
                        self.dismiss_clipboard_menu();
                        self.command_center.show();
                        window.request_redraw();
                    }
                    Some(WorkbenchMenuCommand::KeyboardSettings) => {
                        self.release_remote_mouse();
                        self.dismiss_clipboard_menu();
                        self.command_center.show_settings();
                        window.request_redraw();
                    }
                    Some(WorkbenchMenuCommand::TerminalView) => {
                        self.return_to_live_terminal();
                        self.task_panel.close();
                        window.request_redraw();
                    }
                    Some(WorkbenchMenuCommand::Hosts) => {
                        self.pending_paste = None;
                        self.host_panel.open = true;
                        self.task_panel.close();
                        window.request_redraw();
                    }
                    Some(
                        command @ (WorkbenchMenuCommand::Tasks
                        | WorkbenchMenuCommand::UploadTask
                        | WorkbenchMenuCommand::DownloadTask
                        | WorkbenchMenuCommand::MixedTask),
                    ) => {
                        if self.tasks.is_some() {
                            self.pending_paste = None;
                            let selection = self
                                .host_panel
                                .open
                                .then(|| self.host_panel.selection())
                                .flatten();
                            self.host_panel.open = false;
                            match (command, selection) {
                                (WorkbenchMenuCommand::Tasks, Some(selection)) => {
                                    self.task_panel.use_selection(selection)
                                }
                                (WorkbenchMenuCommand::UploadTask, Some(selection)) => {
                                    self.task_panel.use_upload_selection(selection)
                                }
                                (WorkbenchMenuCommand::DownloadTask, Some(selection)) => {
                                    self.task_panel.use_download_selection(selection)
                                }
                                (WorkbenchMenuCommand::MixedTask, Some(selection)) => {
                                    self.task_panel.use_mixed_selection(selection)
                                }
                                (WorkbenchMenuCommand::Tasks, None) => {
                                    self.task_panel.open_commands()
                                }
                                (WorkbenchMenuCommand::UploadTask, None) => {
                                    self.task_panel.open_upload()
                                }
                                (WorkbenchMenuCommand::DownloadTask, None) => {
                                    self.task_panel.open_download()
                                }
                                _ => self.task_panel.open_mixed(),
                            }
                            window.request_redraw();
                        }
                    }
                    Some(WorkbenchMenuCommand::SyncInput) => {
                        self.pending_paste = None;
                        if let Some(sync) = &self.sync_input {
                            sync.lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                .panel_open = true;
                        }
                        window.request_redraw();
                    }
                    Some(WorkbenchMenuCommand::QuickCommands) => {
                        self.close_terminal_search();
                        if let Some(sync) = &self.sync_input {
                            sync.lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                .open_quick_commands(
                                    self.workspace.window_id,
                                    self.current_workspace_tab,
                                );
                        }
                        window.request_redraw();
                    }
                    Some(WorkbenchMenuCommand::LoadQuickCommand(id)) => {
                        let loaded = self.sync_input.as_ref().is_some_and(|sync| {
                            sync.lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                .load_palette_command(
                                    self.workspace.window_id,
                                    self.current_workspace_tab,
                                    id,
                                )
                        });
                        if loaded {
                            self.close_terminal_search();
                        } else {
                            self.view_model.input_warning = Some(
                                "快捷命令未载入：请先处理命令栏草稿，或刷新快捷命令列表。".into(),
                            );
                        }
                        window.request_redraw();
                    }
                    Some(WorkbenchMenuCommand::Compose) => {
                        self.close_terminal_search();
                        self.pending_paste = None;
                        if let Some(sync) = &self.sync_input {
                            sync.lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                .open_compose(self.workspace.window_id, self.current_workspace_tab);
                        }
                        window.request_redraw();
                    }
                    Some(WorkbenchMenuCommand::ShellHistory) => {
                        self.terminal_tools_panel.open_commands();
                        window.request_redraw();
                    }
                    Some(WorkbenchMenuCommand::SearchTerminal) => {
                        self.open_terminal_search();
                        window.request_redraw();
                    }
                    Some(WorkbenchMenuCommand::Profiles) => {
                        self.profile_panel.open = true;
                        if let Some(profiles) = &self.profiles {
                            profiles.request(profile_connection::ProfileClientCommand::Refresh);
                        }
                        window.request_redraw();
                    }
                    Some(WorkbenchMenuCommand::SftpFiles) => {
                        if let Some(profile) = self.sftp_profile_for_open() {
                            self.open_sftp_profile(profile);
                        }
                        window.request_redraw();
                    }
                    Some(WorkbenchMenuCommand::OpenSavedSftp(profile)) => {
                        self.open_sftp_profile(profile);
                        window.request_redraw();
                    }
                    Some(WorkbenchMenuCommand::GlobalSettings) => {
                        self.zmodem.open_defaults(false);
                        if let Some(profiles) = &self.profiles {
                            profiles.request(profile_connection::ProfileClientCommand::Vault(
                                cshell_ipc::VaultRequest::new(cshell_ipc::VaultOperation::Status),
                            ));
                        }
                        window.request_redraw();
                    }
                    Some(WorkbenchMenuCommand::VaultSettings) => {
                        self.zmodem.open_defaults(true);
                        if let Some(profiles) = &self.profiles {
                            profiles.request(profile_connection::ProfileClientCommand::Vault(
                                cshell_ipc::VaultRequest::new(cshell_ipc::VaultOperation::Status),
                            ));
                        }
                        window.request_redraw();
                    }
                    Some(WorkbenchMenuCommand::Credentials) => {
                        self.pending_paste = None;
                        let command = self.profile_panel.open_credentials();
                        if let Some(profiles) = &self.profiles {
                            profiles.request(command);
                        }
                        window.request_redraw();
                    }
                    Some(WorkbenchMenuCommand::TerminalUploads) => {
                        self.terminal_upload.show();
                        window.request_redraw();
                    }
                    Some(WorkbenchMenuCommand::ZmodemTransfers) => {
                        self.zmodem.open = true;
                        window.request_redraw();
                    }
                    Some(WorkbenchMenuCommand::Tunnels) => {
                        self.pending_paste = None;
                        self.tunnel_panel.open = true;
                        window.request_redraw();
                    }
                    Some(WorkbenchMenuCommand::ProfileBatch) => {
                        self.pending_paste = None;
                        self.profile_batch_panel.open = true;
                        terminal_ime::disable(&window, self.egui_state.as_mut());
                        self.terminal_ime.cancel();
                        if let Some(profiles) = &self.profiles {
                            profiles.request(profile_connection::ProfileClientCommand::Refresh);
                        }
                        window.request_redraw();
                    }
                    Some(WorkbenchMenuCommand::WorkspaceRecovery) => {
                        if self.workspace_loaded
                            && !self.workspace_runtime_busy
                            && self.workspace.pending_launch.is_none()
                        {
                            self.workspace_layout_error = None;
                            if let Some(c) = &self.workspace_connection {
                                c.pause_reload();
                            }
                            self.workspace_recovery_panel.open = true;
                            self.pending_paste = None;
                            terminal_ime::disable(&window, self.egui_state.as_mut());
                            self.terminal_ime.cancel();
                            window.request_redraw();
                        } else {
                            self.view_model.input_warning = Some(
                                "请等待所有窗口的会话创建/视图关闭完成，再进入工作区恢复".into(),
                            );
                        }
                    }
                    Some(WorkbenchMenuCommand::RetryWorkspaceWindows) => {
                        self.retry_workspace_windows = true;
                    }
                    Some(WorkbenchMenuCommand::DetachWorkspaceGroup) => {
                        if !self.workspace_runtime_busy
                            && let Some((_window, tabs)) = self.workspace.detach_group()
                        {
                            self.transfer_group_to = Some(tabs);
                            self.refresh_workspace_tabs();
                        }
                    }
                    Some(WorkbenchMenuCommand::TerminalPolicies) => {
                        self.pending_paste = None;
                        self.terminal_policy_panel.open = true;
                        terminal_ime::disable(&window, self.egui_state.as_mut());
                        self.terminal_ime.cancel();
                        window.request_redraw();
                    }
                    Some(WorkbenchMenuCommand::ServerResources) => {
                        self.pending_paste = None;
                        self.resources.show();
                        terminal_ime::disable(&window, self.egui_state.as_mut());
                        self.terminal_ime.cancel();
                        window.request_redraw();
                    }
                    Some(WorkbenchMenuCommand::TerminalTools) => {
                        self.pending_paste = None;
                        self.terminal_tools_panel.open = true;
                        terminal_ime::disable(&window, self.egui_state.as_mut());
                        self.terminal_ime.cancel();
                        window.request_redraw();
                    }
                    Some(WorkbenchMenuCommand::SshProviders) => {
                        self.pending_paste = None;
                        self.ssh_provider_panel.open = true;
                        window.request_redraw();
                    }
                    Some(WorkbenchMenuCommand::HostCa) => {
                        self.pending_paste = None;
                        self.host_ca_panel.open = true;
                        window.request_redraw();
                    }
                    Some(WorkbenchMenuCommand::ClipboardPolicy) => {
                        if let Some(policy) = &mut self.clipboard_policy {
                            policy.open = true;
                            policy.refresh();
                        }
                        window.request_redraw();
                    }
                    Some(WorkbenchMenuCommand::SshConnections) => {
                        self.profile_panel.open_ssh_connections();
                        if let Some(profiles) = &self.profiles {
                            profiles.request(profile_connection::ProfileClientCommand::Refresh);
                        }
                        window.request_redraw();
                    }
                    Some(WorkbenchMenuCommand::NewSshProfile) => {
                        self.profile_panel.open_new_ssh_profile();
                        if let Some(profiles) = &self.profiles {
                            profiles.request(profile_connection::ProfileClientCommand::Refresh);
                        }
                        window.request_redraw();
                    }
                    Some(WorkbenchMenuCommand::NewLocalProfile) => {
                        self.profile_panel.set_preferred_local_shell(
                            self.view_model.preferred_local_shell.clone(),
                        );
                        self.profile_panel.open_new_local_profile();
                        if let Some(profiles) = &self.profiles {
                            profiles.request(profile_connection::ProfileClientCommand::Refresh);
                            if self.view_model.local_shells.is_empty() {
                                profiles.request(
                                    profile_connection::ProfileClientCommand::DiscoverLocalShells,
                                );
                            }
                        }
                        window.request_redraw();
                    }
                    Some(WorkbenchMenuCommand::RefreshLocalShells) => {
                        if let Some(profiles) = &self.profiles {
                            profiles.request(
                                profile_connection::ProfileClientCommand::DiscoverLocalShells,
                            );
                        }
                        window.request_redraw();
                    }
                    Some(WorkbenchMenuCommand::OpenLocalShellIndex(index)) => {
                        if self.open_local_shell_index(index) {
                            window.request_redraw();
                        }
                    }
                    Some(WorkbenchMenuCommand::OpenLocalShellInGroup(index, group_id)) => {
                        if self.open_local_shell_in_group(index, group_id) {
                            window.request_redraw();
                        }
                    }
                    Some(WorkbenchMenuCommand::OpenSavedProfile(id)) => {
                        self.task_panel.close();
                        profile_command =
                            Some(profile_connection::ProfileClientCommand::OpenProfile(id));
                    }
                    Some(WorkbenchMenuCommand::OpenSavedProfileInGroup(id, group_id)) => {
                        if (self.workspace_loaded || self.workspace_connection.is_none())
                            && self.workspace.pending_launch.is_none()
                            && self.closing_workspace_tab.is_none()
                            && self.pending_close_tabs.is_empty()
                            && self.workspace.focus_group(group_id)
                        {
                            self.task_panel.close();
                            profile_command =
                                Some(profile_connection::ProfileClientCommand::OpenProfile(id));
                        }
                    }
                    Some(WorkbenchMenuCommand::EditSavedProfile(id)) => {
                        if self.profile_panel.open_profile_editor(id) {
                            window.request_redraw();
                        }
                    }
                    Some(WorkbenchMenuCommand::Quit) => event_loop.exit(),
                    Some(WorkbenchMenuCommand::DisconnectSsh) => {
                        self.request_ssh_control(false);
                        window.request_redraw();
                    }
                    Some(WorkbenchMenuCommand::ReconnectSshTab(tab)) => {
                        self.activate_workspace_tab(tab);
                        if self.current_workspace_tab == Some(tab) {
                            self.request_ssh_control(true);
                        }
                        window.request_redraw();
                    }
                    Some(
                        WorkbenchMenuCommand::ReconnectSsh
                        | WorkbenchMenuCommand::ReconnectNewShell,
                    ) => {
                        self.request_ssh_control(true);
                        window.request_redraw();
                    }
                    Some(WorkbenchMenuCommand::TerminateSession(id)) => {
                        self.request_termination(id);
                        window.request_redraw();
                    }
                    Some(WorkbenchMenuCommand::CloseView) => {
                        if let Some(tab) = self.current_workspace_tab {
                            self.close_workspace_tab(tab);
                            window.request_redraw();
                        }
                    }
                    Some(WorkbenchMenuCommand::NewWorkspaceWindow) => {
                        if self.workspace_loaded
                            && self.workspace.writable
                            && self.workspace.new_window().is_some()
                        {
                            self.refresh_workspace_tabs();
                        }
                    }
                    Some(WorkbenchMenuCommand::MoveTabToWindow(tab, target)) => {
                        if self.workspace_loaded
                            && self.workspace.writable
                            && self.workspace.pending_launch.is_none()
                            && self.closing_workspace_tab.is_none()
                            && self.pending_close_tabs.is_empty()
                            && self.workspace.move_to_window(tab, target)
                        {
                            self.transfer_to = Some((tab, target));
                            self.refresh_workspace_tabs();
                        }
                    }
                    Some(WorkbenchMenuCommand::SplitWorkspace(axis)) => {
                        if self.workspace_loaded
                            && self.workspace.pending_launch.is_none()
                            && let Some(tab) = self.workspace.split(axis)
                        {
                            self.activate_workspace_tab(tab);
                        }
                    }
                    Some(WorkbenchMenuCommand::MoveTabToGroup(tab, group)) => {
                        if self.workspace.pending_launch.is_none() {
                            self.workspace.move_to_group(tab, group);
                            self.activate_workspace_tab(tab);
                        }
                    }
                    Some(WorkbenchMenuCommand::ResizeSplit(pane, ratio)) => {
                        self.workspace.set_ratio(pane, ratio);
                        self.refresh_workspace_tabs();
                    }
                    Some(WorkbenchMenuCommand::NewWorkspaceTab) => {
                        self.new_workspace_tab();
                    }
                    Some(WorkbenchMenuCommand::NewWorkspaceTabInGroup(group_id)) => {
                        self.new_workspace_tab_in_group(group_id);
                    }
                    Some(WorkbenchMenuCommand::CloneWorkspaceSession(source)) => {
                        self.clone_terminal_tab(source, false)
                    }
                    Some(WorkbenchMenuCommand::CloneSshChannel(source)) => {
                        self.clone_terminal_tab(source, true)
                    }
                    Some(WorkbenchMenuCommand::OpenWorkspaceTab(tab)) => {
                        self.open_workspace_tab(tab);
                    }
                    Some(WorkbenchMenuCommand::CloseWorkspaceTab(tab)) => {
                        self.close_workspace_tab(tab);
                    }
                    Some(WorkbenchMenuCommand::CloseWorkspaceTabs(scope)) => {
                        self.request_close_workspace_tabs(scope, false);
                        window.request_redraw();
                    }
                    Some(WorkbenchMenuCommand::ConfirmCloseWorkspaceTabs(scope)) => {
                        self.request_close_workspace_tabs(scope, true);
                        window.request_redraw();
                    }
                    Some(WorkbenchMenuCommand::MoveWorkspaceTab(tab, delta))
                        if self.workspace.pending_launch.is_none() =>
                    {
                        self.workspace.move_tab(tab, delta);
                        self.refresh_workspace_tabs();
                    }
                    Some(WorkbenchMenuCommand::MoveWorkspaceTab(_, _)) => {}
                    None => {}
                }
                if self.view_model.confirm_batch_close.is_none() {
                    self.pending_batch_close_confirm = None;
                }
                if let Some(report) = self.terminal_policy_panel.take_launch() {
                    // The normal workspace launch lifecycle owns the new tab and
                    // prevents switching another launch into its pending slot.
                    if self.prepare_profile_tab(report.context.profile_id)
                        && let Some(daemon) = &self.daemon
                    {
                        if daemon.open_terminal_context(report.clone()) {
                            self.pending_terminal_context = Some(report);
                            self.pending_tab = None;
                            self.terminal_surface = TerminalSurfaceModel::default();
                            self.terminal_decorations = TerminalDecorations::default();
                            self.terminal_clipboard = terminal_clipboard::State::default();
                            self.log_surface = None;
                            self.terminal_scrollback = false;
                        } else {
                            self.workspace.pending_launch = None;
                            self.pending_launch_local_program = None;
                        }
                    }
                }
                if let Some(profile) = self.profile_panel.take_cancelled_connection() {
                    self.dismiss_failed_connection(profile);
                }
                if let Some(command) = profile_command {
                    match command {
                        action @ (profile_connection::ProfileClientCommand::OpenProfile(_)
                        | profile_connection::ProfileClientCommand::OpenProfileOptions(
                            _,
                        )) => {
                            let (id, options) = match action {
                                profile_connection::ProfileClientCommand::OpenProfile(id) => {
                                    (id, false)
                                }
                                profile_connection::ProfileClientCommand::OpenProfileOptions(
                                    id,
                                ) => (id, true),
                                _ => unreachable!(),
                            };
                            let prepared = self.prepare_profile_tab(id);
                            if prepared && let Some(daemon) = &self.daemon {
                                self.pending_tab = None;
                                if if options {
                                    daemon.open_profile_options(id)
                                } else {
                                    daemon.open_profile(id)
                                } {
                                    self.profile_panel.finish_open();
                                    self.terminal_surface = TerminalSurfaceModel::default();
                                    self.terminal_decorations = TerminalDecorations::default();
                                    self.terminal_clipboard = terminal_clipboard::State::default();
                                    self.log_surface = None;
                                    self.terminal_scrollback = false;
                                } else {
                                    self.workspace.pending_launch = None;
                                    self.pending_launch_local_program = None;
                                    self.view_model.input_warning =
                                        Some("连接请求未提交，请等待当前操作完成后重试。".into());
                                }
                            }
                        }
                        profile_connection::ProfileClientCommand::OpenLocal(id, options) => {
                            let prepared = self.prepare_profile_tab(id);
                            if prepared && let Some(daemon) = &self.daemon {
                                self.pending_tab = None;
                                if daemon.open_local_profile(id, options) {
                                    self.profile_panel.finish_open();
                                    self.terminal_surface = TerminalSurfaceModel::default();
                                    self.terminal_decorations = TerminalDecorations::default();
                                    self.terminal_clipboard = terminal_clipboard::State::default();
                                    self.log_surface = None;
                                    self.terminal_scrollback = false;
                                } else {
                                    self.workspace.pending_launch = None;
                                    self.pending_launch_local_program = None;
                                    self.view_model.input_warning =
                                        Some("连接请求未提交，请等待当前操作完成后重试。".into());
                                }
                            }
                        }
                        other => {
                            if let Some(profiles) = &self.profiles
                                && !profiles.request(other)
                            {
                                self.profile_panel.request_failed();
                            }
                        }
                    }
                }
                if let Some(command) = clipboard_command
                    && let Some(clipboard) = &self.clipboard
                    && !clipboard.decide(command)
                {
                    self.view_model.input_warning = Some("剪贴板确认队列已满；请重新确认。".into());
                }
                self.apply_terminal_scroll_navigation(return_to_live, scrollbar_action);
                self.apply_search_return_request();
                self.schedule_egui_repaint(&full_output, std::time::Instant::now());
                let egui::FullOutput {
                    mut platform_output,
                    mut textures_delta,
                    shapes,
                    pixels_per_point,
                    ..
                } = full_output;
                self.terminal_ime.set_target(self.ime_target());
                let ime_rect = self.ime_rect(terminal_rect, pixels_per_point);
                self.terminal_ime.output(&mut platform_output, ime_rect);
                if self.renderer_needs_font_upload {
                    let image = self.egui_context.fonts(|fonts| fonts.image());
                    textures_delta.push(
                        egui::TextureId::default(),
                        egui::epaint::ImageDelta::full(image, Default::default()),
                    );
                }
                if self.window_active
                    && (self.log_surface.is_none() || self.terminal_scrollback)
                    && self.pending_paste.is_none()
                    && !(self.terminal_tools_panel.open || self.resources.open)
                    && !self.profile_batch_panel.open
                    && !self.terminal_policy_panel.open
                    && !self.workspace_recovery_panel.open
                    && !self.view_model.help_open()
                    && !self.view_model.confirm_open()
                    && !self.view_model.tab_navigator.open
                    && self
                        .egui_context
                        .memory(|memory| memory.focused().is_none())
                    && let Some(update) = &mut platform_output.accesskit_update
                {
                    update.focus = terminal_accessibility::terminal_node_id().accesskit_id();
                }
                if let Some(egui_state) = &mut self.egui_state {
                    egui_state.handle_platform_output_with_event_loop(
                        &window,
                        event_loop,
                        platform_output,
                    );
                }
                if clipboard_action.is_some() {
                    window.request_redraw();
                    self.egui_context.memory_mut(|m| {
                        if let Some(id) = m.focused() {
                            m.surrender_focus(id);
                        }
                    });
                }
                match clipboard_action {
                    Some(terminal_clipboard::Action::Copy) => self.copy_terminal_selection(),
                    Some(terminal_clipboard::Action::Interrupt(session)) => {
                        self.send_current_terminal_interrupt(session);
                    }
                    Some(terminal_clipboard::Action::Paste) => {
                        self.paste_from_clipboard(&window, false)
                    }
                    Some(terminal_clipboard::Action::Edit) => {
                        self.paste_from_clipboard(&window, true)
                    }
                    Some(action) => self.handle_terminal_context_action(action),
                    None => {}
                }
                if cancel_paste || confirm_paste {
                    self.egui_context.memory_mut(|m| {
                        if let Some(id) = m.focused() {
                            m.surrender_focus(id);
                        }
                    });
                    if let Some(sync) = &self.sync_input {
                        sync.lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .focus_terminal();
                    }
                }
                if cancel_paste {
                    self.pending_paste = None;
                } else if confirm_paste && let Some(pending) = self.pending_paste.take() {
                    if self.active_terminal_session_id() == Some(pending.session_id)
                        && self.terminal_clipboard.review.is_valid()
                    {
                        if pending.local_only {
                            if let Some(tab) = pending.target_tab {
                                self.submit_local_drop_paste(tab, pending.session_id, pending.text);
                            } else {
                                self.view_model.input_warning =
                                    Some("目标本地终端已变化，拖入路径未发送".to_owned());
                            }
                            window.request_redraw();
                        } else {
                            self.submit_paste(pending.text, &window);
                        }
                    } else {
                        self.view_model.input_warning =
                            Some("目标已变化或预览已过期，请重新粘贴".to_owned());
                    }
                }
                if let Some(drop) = pending_local_drop {
                    let scale = window.scale_factor() as f32;
                    self.handle_local_terminal_drop(
                        drop.tab,
                        drop.dialect,
                        drop.wsl_distro.as_deref(),
                        &drop.paths,
                        drop.blocked,
                        scale,
                    );
                    window.request_redraw();
                }
                if close_search {
                    self.close_terminal_search();
                } else {
                    if search_changed {
                        if self.log_surface.is_some() {
                            self.schedule_history_search(
                                HistorySearchDirection::Backward,
                                None,
                                true,
                            );
                        } else {
                            self.schedule_terminal_search(true);
                        }
                    }
                    if search_navigation != 0 {
                        if self.log_surface.is_some() {
                            self.navigate_history_search(search_navigation);
                        } else {
                            self.navigate_terminal_search(search_navigation);
                        }
                    }
                }
                let font_pixels = self
                    .view_model
                    .terminal_font_pixels
                    .unwrap_or(cshell_domain::DEFAULT_TERMINAL_FONT_PIXELS)
                    .clamp(
                        cshell_domain::MIN_TERMINAL_FONT_PIXELS,
                        cshell_domain::MAX_TERMINAL_FONT_PIXELS,
                    );
                self.view_model.terminal_font_pixels = Some(font_pixels);
                if let Some(renderer) = &mut self.renderer {
                    if self
                        .saved_font_pixels
                        .is_some_and(|saved| saved != font_pixels)
                    {
                        self.terminal_mouse.zoom = None;
                        self.view_model.terminal_zoom_pixels = None;
                    }
                    let display_pixels = self.terminal_mouse.zoom.unwrap_or(font_pixels);
                    let font_result = renderer.set_font_size(display_pixels);
                    if let Err(error) = &font_result {
                        self.terminal_mouse.zoom = None;
                        self.view_model.terminal_zoom_pixels = None;
                        self.view_model.input_warning = Some(format!("字号未能更新：{error}"));
                    } else {
                        if matches!(font_result, Ok(true)) {
                            self.clear_clipboard_selection();
                        }
                        if matches!(font_result, Ok(true))
                            && let Some(e2e) = &mut self.window_e2e
                        {
                            e2e.note_font_size_change();
                        }
                        if self.saved_font_pixels != Some(font_pixels) {
                            if let Some(path) = &self.display_settings_path
                                && let Err(error) = display_settings::save(path, font_pixels)
                            {
                                self.view_model.input_warning =
                                    Some(format!("字号已生效，但设置未能保存：{error}"));
                            }
                            self.saved_font_pixels = Some(font_pixels);
                        }
                    }
                }
                let split_frames = if self.task_panel.open {
                    None
                } else {
                    self.prepare_split_frames(pixels_per_point)
                };
                let active_theme = self.theme_for_tab(self.current_workspace_tab);
                let highlight_setup = self.active_terminal_session_id().map(|session| {
                    let profile = self
                        .daemon
                        .as_ref()
                        .and_then(|d| d.session_profile(session));
                    let (revision, rules) =
                        self.terminal_tools_panel.highlight_rules(session, profile);
                    (session, revision, rules)
                });
                let show_terminal_cursor = self.cursor_blink.visible()
                    && self
                        .current_workspace_tab
                        .and_then(|tab| self.view_model.ssh_tab_states.get(&tab))
                        .is_none_or(|state| *state == cshell_ui::SshConnectionState::Connected);
                let Some(renderer) = &mut self.renderer else {
                    return;
                };
                renderer.set_theme(active_theme);
                let paint_jobs = self.egui_context.tessellate(shapes, pixels_per_point);
                let viewport = TerminalViewport::from_logical_rect(terminal_rect, pixels_per_point);
                let viewport_rows = renderer.viewport_rows(viewport);
                self.terminal_viewport = Some(viewport);
                self.viewport_rows = viewport_rows;
                if self.log_surface.is_none()
                    && !self.task_panel.open
                    && let Some(daemon) = &self.daemon
                {
                    daemon.request_resize(
                        viewport_rows,
                        renderer.viewport_columns(viewport),
                        viewport.width.min(u32::from(u16::MAX)) as u16,
                        viewport.height.min(u32::from(u16::MAX)) as u16,
                    );
                }
                let egui_frame = EguiFrame {
                    paint_jobs: &paint_jobs,
                    textures_delta: &mut textures_delta,
                    pixels_per_point,
                };
                let render_result = if self.task_panel.open {
                    let frame = self
                        .task_panel
                        .frame(renderer.viewport_columns(viewport), viewport_rows);
                    renderer.render_log(
                        frame.as_ref(),
                        viewport,
                        &self.task_panel.output_decorations,
                        Some(egui_frame),
                    )
                } else if let Some(frames) = &split_frames {
                    let panes: Vec<_> = frames
                        .iter()
                        .map(|frame| cshell_render::PaneFrame {
                            viewport: frame.viewport,
                            theme: frame.theme,
                            content: if frame.log.is_some() {
                                cshell_render::PaneContent::Log {
                                    frame: frame.log.as_ref(),
                                    decorations: &frame.log_decorations,
                                }
                            } else {
                                cshell_render::PaneContent::Terminal {
                                    frame: frame.terminal.as_ref(),
                                    decorations: &frame.decorations,
                                    cursor_visible: frame.focused && show_terminal_cursor,
                                }
                            },
                        })
                        .collect();
                    renderer.render_panes(&panes, Some(egui_frame))
                } else if let Some(log_surface) = &mut self.log_surface {
                    let viewport_columns = renderer.viewport_columns(viewport);
                    if let Some(request) = log_surface.request_reflow(viewport_columns)
                        && self.log_reflow.as_ref().is_none_or(|worker| {
                            !worker.submit(request, self.current_workspace_tab)
                        })
                    {
                        log_surface.reflow_failed();
                    }
                    if let Some(request) = log_surface.take_page_request(viewport_rows) {
                        if let Some(daemon) = &self.daemon {
                            if self.terminal_scrollback {
                                daemon.request_terminal_history_page(request);
                            } else {
                                daemon.request_log_page(request);
                            }
                        } else if let Some(e2e) = &mut self.window_e2e {
                            let page = e2e.page_for(request);
                            if let Err(error) = log_surface.submit_page(page) {
                                e2e.fail(format!("generated log page was rejected: {error}"));
                            }
                        }
                    }
                    let frame = self
                        .terminal_clipboard
                        .history_frame
                        .clone()
                        .or_else(|| log_surface.prepare_frame(viewport_rows));
                    if let (Some((session, revision, rules)), Some(worker), Some(frame)) =
                        (&highlight_setup, &mut self.highlight_worker, &frame)
                    {
                        worker.log(
                            *session,
                            *revision,
                            rules.clone(),
                            frame,
                            &mut self.log_decorations,
                        );
                    }
                    renderer.render_log(
                        frame.as_ref(),
                        viewport,
                        &self.log_decorations,
                        Some(egui_frame),
                    )
                } else {
                    let mut frame = self.terminal_surface.prepare_frame(0, viewport_rows);
                    if let (Some(frame), Some(snapshot)) =
                        (&mut frame, &self.terminal_clipboard.snapshot)
                    {
                        frame.snapshot = snapshot.clone();
                        frame.plan.generation = snapshot.generation;
                    }
                    if let (Some((session, revision, rules)), Some(worker), Some(frame)) =
                        (&highlight_setup, &mut self.highlight_worker, &frame)
                    {
                        worker.terminal(
                            *session,
                            *revision,
                            rules.clone(),
                            frame.snapshot.clone(),
                            &mut self.terminal_decorations,
                        );
                    }
                    renderer.render(
                        frame.as_ref(),
                        viewport,
                        &self.terminal_decorations,
                        show_terminal_cursor,
                        Some(egui_frame),
                    )
                };
                // A surface/device failure can return before GPU texture upload. The next
                // renderer recreates egui's font texture; clear this frame's abandoned deltas.
                textures_delta.clear();
                match render_result {
                    Ok(outcome) => {
                        if outcome == RenderOutcome::Skipped
                            && let Some(e2e) = &mut self.window_e2e
                        {
                            e2e.note_skipped_present();
                        }
                        if outcome == RenderOutcome::Presented && !self.terminal_frame_presented {
                            let has_terminal_text = split_frames.as_ref().map_or_else(
                                || {
                                    self.log_surface.is_none()
                                        && self.terminal_surface.latest_snapshot().is_some_and(
                                            |s| {
                                                s.cells.iter().any(|cell| {
                                                    cell.character != ' ' && cell.character != '\0'
                                                })
                                            },
                                        )
                                },
                                |frames| {
                                    frames.iter().any(|frame| {
                                        frame.terminal.as_ref().is_some_and(|f| {
                                            f.snapshot.cells.iter().any(|cell| {
                                                cell.character != ' ' && cell.character != '\0'
                                            })
                                        })
                                    })
                                },
                            );
                            self.terminal_frame_presented =
                                renderer.rendered_vertices() > 0 && has_terminal_text;
                        }
                        self.renderer_needs_font_upload = false;
                        if outcome == RenderOutcome::Presented
                            && let (Some(e2e), Some(log_surface)) =
                                (&mut self.window_e2e, &mut self.log_surface)
                        {
                            e2e.on_present(
                                log_surface,
                                &window,
                                viewport_rows,
                                renderer.rendered_vertices(),
                            );
                            if let Some(pixels) = e2e.requested_font_size() {
                                self.view_model.terminal_font_pixels = Some(pixels);
                            }
                            if e2e.should_inject_device_loss() {
                                renderer.simulate_device_loss();
                            }
                        }
                    }
                    Err(WindowRendererError::DeviceLost) => {
                        tracing::warn!("window rendering device was lost; recreating renderer");
                        self.renderer = None;
                        self.renderer_recovery
                            .note_failure(std::time::Instant::now());
                    }
                    Err(error) => {
                        if let Some(e2e) = &mut self.window_e2e {
                            e2e.fail(format!("window render/present failed: {error}"));
                        }
                        tracing::error!(%error, "terminal frame rendering failed");
                        self.renderer = None;
                        self.renderer_recovery
                            .note_failure(std::time::Instant::now());
                    }
                }
            }
            _ => {}
        }
    }
}

impl DesktopApp {
    fn active_terminal_session_id(&self) -> Option<SessionId> {
        let view = self.daemon.as_ref()?.view();
        let session_id = view.session_id?;
        (view.connected
            && self.view_model.selected == Some(session_id)
            && self
                .current_workspace_tab
                .is_none_or(|tab| self.workspace.sessions.get(&tab) == Some(&session_id)))
        .then_some(session_id)
    }

    fn submit_paste(&mut self, text: String, window: &Window) {
        let accepted = self.submit_terminal_action(InputAction::Paste {
            text,
            bracketed: true,
        });
        if accepted {
            self.view_model.input_warning = None;
            self.cursor_blink.note_activity(std::time::Instant::now());
        } else {
            self.view_model.input_warning = Some("终端未连接或输入队列已满，粘贴未发送".to_owned());
            tracing::warn!("terminal paste was not accepted by the daemon client");
        }
        window.request_redraw();
    }

    fn bump_terminal_decorations(&mut self) {
        self.terminal_decorations.revision = self.terminal_decorations.revision.wrapping_add(1);
    }

    fn schedule_terminal_search(&mut self, reset_active: bool) {
        self.terminal_search_revision = self.terminal_search_revision.wrapping_add(1);
        self.terminal_decorations.search = Default::default();
        self.terminal_search_error = None;
        if reset_active {
            self.terminal_decorations.active_search_match = None;
        }
        self.bump_terminal_decorations();
        let Some(snapshot) = self
            .terminal_clipboard
            .snapshot
            .as_ref()
            .or_else(|| self.terminal_surface.latest_snapshot())
            .cloned()
        else {
            self.terminal_search_requested_generation = None;
            return;
        };
        self.terminal_search_requested_generation = Some(snapshot.generation);
        if self.terminal_search_query.is_empty() {
            return;
        }
        if let Some(search) = &self.terminal_search {
            search.submit(TerminalSearchRequest {
                revision: self.terminal_search_revision,
                snapshot,
                query: self.terminal_search_query.clone(),
                options: self.terminal_search_options,
            });
        }
    }

    fn navigate_terminal_search(&mut self, direction: i8) {
        let count = self.terminal_decorations.search.matches.len();
        if count == 0 {
            return;
        }
        let current = self
            .terminal_decorations
            .active_search_match
            .unwrap_or(0)
            .min(count - 1);
        self.terminal_decorations.active_search_match = Some(if direction < 0 {
            current.checked_sub(1).unwrap_or(count - 1)
        } else {
            (current + 1) % count
        });
        self.bump_terminal_decorations();
    }

    fn history_search_request(
        &self,
        revision: u64,
        direction: HistorySearchDirection,
        cursor: Option<(u64, u32)>,
    ) -> DesktopHistorySearchRequest {
        DesktopHistorySearchRequest {
            revision,
            query: self.terminal_search_query.clone(),
            case_sensitive: self.terminal_search_options.case_sensitive,
            whole_word: self.terminal_search_options.whole_word,
            regex: self.terminal_search_options.regex,
            direction,
            cursor,
        }
    }

    fn schedule_history_search(
        &mut self,
        direction: HistorySearchDirection,
        cursor: Option<(u64, u32)>,
        reset_active: bool,
    ) {
        self.remember_search_position();
        self.terminal_search_revision = self.terminal_search_revision.wrapping_add(1);
        self.terminal_search_error = None;
        self.history_search_direction = Some(direction);
        if reset_active {
            self.log_decorations.revision = self.log_decorations.revision.wrapping_add(1);
            self.log_decorations.active_search_match = None;
        }
        let Some(daemon) = &self.daemon else {
            self.terminal_search_error =
                Some("history search requires a daemon session".to_owned());
            return;
        };
        if self.terminal_search_query.is_empty() {
            daemon.cancel_history_search();
            return;
        }
        if let Err(error) = validate_terminal_search_query(
            &self.terminal_search_query,
            self.terminal_search_options,
        ) {
            self.terminal_search_error = Some(error.to_string());
            daemon.cancel_history_search();
            return;
        }
        daemon.request_history_search(self.history_search_request(
            self.terminal_search_revision,
            direction,
            cursor,
        ));
    }

    fn navigate_history_search(&mut self, direction: i8) {
        let search_direction = if direction < 0 {
            HistorySearchDirection::Backward
        } else {
            HistorySearchDirection::Forward
        };
        let cursor = self
            .log_decorations
            .active_search_match
            .as_ref()
            .map(|matched| {
                (
                    matched.line_id,
                    if direction < 0 {
                        matched.byte_range.start
                    } else {
                        matched.byte_range.end
                    },
                )
            });
        self.schedule_history_search(search_direction, cursor, false);
    }

    fn close_terminal_search(&mut self) {
        self.terminal_search_open = false;
        self.terminal_search_focus_requested = false;
        self.egui_context.memory_mut(|m| {
            if let Some(id) = m.focused() {
                m.surrender_focus(id);
            }
        });
        self.terminal_search_revision = self.terminal_search_revision.wrapping_add(1);
        self.terminal_search_requested_generation = None;
        self.terminal_search_error = None;
        self.history_search_direction = None;
        self.submitted_history_search = None;
        if let Some(daemon) = &self.daemon {
            daemon.cancel_history_search();
        }
        self.log_decorations.revision = self.log_decorations.revision.wrapping_add(1);
        self.log_decorations.active_search_match = None;
        self.terminal_decorations.search = Default::default();
        self.terminal_decorations.active_search_match = None;
        self.bump_terminal_decorations();
    }

    fn terminal_point_at(
        &self,
        position: winit::dpi::PhysicalPosition<f64>,
    ) -> Option<TerminalCellPoint> {
        let (rows, cols) = if let Some(snapshot) = &self.terminal_clipboard.snapshot {
            (snapshot.rows, snapshot.cols)
        } else if let Some(frame) = self
            .log_surface
            .as_ref()
            .and_then(|s| s.prepare_frame(self.viewport_rows))
        {
            (self.viewport_rows, frame.layout_columns)
        } else {
            let snapshot = self.terminal_surface.latest_snapshot()?;
            (snapshot.rows, snapshot.cols)
        };
        self.terminal_point_for_grid(position, rows, cols, false)
    }
}

#[cfg(test)]
fn terminal_point_at(
    position: winit::dpi::PhysicalPosition<f64>,
    viewport: TerminalViewport,
    rows: u16,
    cols: u16,
) -> Option<TerminalCellPoint> {
    if rows == 0
        || cols == 0
        || position.x < f64::from(viewport.x)
        || position.y < f64::from(viewport.y)
        || position.x >= f64::from(viewport.x.saturating_add(viewport.width))
        || position.y >= f64::from(viewport.y.saturating_add(viewport.height))
    {
        return None;
    }
    let x = position.x - f64::from(viewport.x);
    let y = position.y - f64::from(viewport.y);
    Some(TerminalCellPoint {
        row: ((y * f64::from(rows) / f64::from(viewport.height.max(1))) as u16).min(rows - 1),
        column: ((x * f64::from(cols) / f64::from(viewport.width.max(1))) as u16).min(cols - 1),
    })
}

fn is_terminal_copy_shortcut(event: &winit::event::KeyEvent, modifiers: ModifiersState) -> bool {
    matches_terminal_copy_shortcut(event.state, event.repeat, &event.logical_key, modifiers)
}
fn matches_terminal_copy_shortcut(
    state: ElementState,
    repeat: bool,
    key: &Key,
    modifiers: ModifiersState,
) -> bool {
    state == ElementState::Pressed
        && !repeat
        && !modifiers.alt_key()
        && ((matches!(key, Key::Character(text) if text.eq_ignore_ascii_case("c"))
            && (modifiers.super_key() || (modifiers.control_key() && modifiers.shift_key())))
            || (key == &Key::Named(NamedKey::Insert)
                && modifiers.control_key()
                && !modifiers.shift_key()
                && !modifiers.super_key()))
}

fn is_terminal_paste_shortcut(event: &winit::event::KeyEvent, modifiers: ModifiersState) -> bool {
    matches_terminal_paste_shortcut(event.state, event.repeat, &event.logical_key, modifiers)
}

fn matches_terminal_paste_shortcut(
    state: ElementState,
    repeat: bool,
    key: &Key,
    modifiers: ModifiersState,
) -> bool {
    state == ElementState::Pressed
        && !repeat
        && !modifiers.alt_key()
        && ((matches!(key, Key::Character(text) if text.eq_ignore_ascii_case("v"))
            && (modifiers.super_key() || (modifiers.control_key() && modifiers.shift_key())))
            || (key == &Key::Named(NamedKey::Insert)
                && modifiers.shift_key()
                && !modifiers.control_key()
                && !modifiers.super_key()))
}

#[cfg(windows)]
#[allow(unsafe_code)]
fn current_window_logical_cursor(window: &Window) -> Option<egui::Pos2> {
    use windows_sys::Win32::{Foundation::POINT, UI::WindowsAndMessaging::GetCursorPos};
    let inner = window.inner_position().ok()?;
    let mut point = POINT { x: 0, y: 0 };
    // SAFETY: GetCursorPos writes screen coordinates into a valid stack POINT.
    let ok = unsafe { GetCursorPos(&mut point) };
    if ok == 0 {
        return None;
    }
    let scale = window.scale_factor() as f32;
    if scale <= 0.0 {
        return None;
    }
    Some(egui::pos2(
        (point.x - inner.x) as f32 / scale,
        (point.y - inner.y) as f32 / scale,
    ))
}

#[cfg(not(windows))]
fn current_window_logical_cursor(_window: &Window) -> Option<egui::Pos2> {
    None
}

fn requires_paste_confirmation(text: &str) -> bool {
    cshell_application::SyncInputRisk::inspect_text(text).requires_confirmation()
        || sync_input::compose::has_truncated_preview_line(text)
}

fn decide_terminal_paste(text: Option<String>) -> Result<PasteDecision, String> {
    let text = text
        .filter(|text| !text.is_empty())
        .ok_or("剪贴板没有可用文本")?;
    if text.len() > MAX_TERMINAL_INPUT_BYTES {
        return Err(format!(
            "粘贴内容超过 {} MiB 上限，未发送",
            MAX_TERMINAL_INPUT_BYTES / (1024 * 1024)
        ));
    }
    if requires_paste_confirmation(&text) {
        Ok(PasteDecision::Confirm(text))
    } else {
        Ok(PasteDecision::Immediate(text))
    }
}

#[cfg(test)]
fn paste_preview(text: &str) -> String {
    let mut preview = String::new();
    let mut chars = text.chars();
    for ch in chars.by_ref().take(400) {
        match ch {
            '\n' => preview.push_str("\\n\n"),
            '\r' => preview.push_str("\\r"),
            '\t' => preview.push_str("\\t"),
            ch if ch.is_control() => preview.push_str(&format!("\\u{{{:x}}}", u32::from(ch))),
            ch => preview.push(ch),
        }
    }
    if chars.next().is_some() {
        preview.push_str("\n…（仅预览前 400 个字符）");
    }
    preview
}

fn is_terminal_search_shortcut(event: &winit::event::KeyEvent, modifiers: ModifiersState) -> bool {
    workbench_navigation::shortcut(event.state, &event.logical_key, modifiers, "f")
}

fn truncate_utf8_bytes(text: &mut String, maximum: usize) {
    if text.len() <= maximum {
        return;
    }
    let mut boundary = maximum;
    while !text.is_char_boundary(boundary) {
        boundary = boundary.saturating_sub(1);
    }
    text.truncate(boundary);
}

#[cfg(test)]
fn register_terminal_click(
    state: &mut TerminalClickState,
    point: TerminalCellPoint,
    now: std::time::Instant,
) -> u8 {
    terminal_clipboard::click_policy::register(
        state,
        point,
        None,
        now,
        TERMINAL_MULTI_CLICK_INTERVAL,
        [0.0; 2],
    )
}

fn matches_terminal_select_all(key: &Key, modifiers: ModifiersState, mac: bool) -> bool {
    matches!(key, Key::Character(s) if s.eq_ignore_ascii_case("a"))
        && ((!modifiers.alt_key()
            && !modifiers.super_key()
            && modifiers.control_key()
            && modifiers.shift_key())
            || (mac && modifiers == ModifiersState::SUPER))
}

impl DesktopApp {
    fn terminal_keyboard_available(&self) -> bool {
        self.active_terminal_session_id().is_some() && self.terminal_keyboard_context_available()
    }

    fn terminal_keyboard_context_available(&self) -> bool {
        !self.command_center.blocks_input()
            && (self.log_surface.is_none() || self.terminal_scrollback)
            && self.pending_paste.is_none()
            && !self.task_panel.open
            && !self.host_panel.open
            && !self.terminal_search_open
            && !(self.profile_panel.is_dialog_open()
                || self.zmodem.blocks_input()
                || (self.keyboard_auth.blocks_input() || jump_reuse_panel::active()))
            && !self.tunnel_panel.open
            && !self.host_ca_panel.open
            && !(self.terminal_tools_panel.open || self.resources.open)
            && !self.profile_batch_panel.open
            && !self.terminal_policy_panel.open
            && !self.workspace_recovery_panel.open
            && !self.ssh_provider_panel.open
            && !self.view_model.help_open()
            && !self.view_model.confirm_open()
            && !self.view_model.tab_navigator.open
            && !self.sync_blocks_input()
    }
}

fn terminal_key_bypasses_egui(
    key: &Key,
    modifiers: ModifiersState,
    terminal_available: bool,
    egui_wants_keyboard: bool,
) -> bool {
    terminal_available
        && !egui_wants_keyboard
        && (key == &Key::Named(NamedKey::Tab)
            || is_terminal_force_interrupt_key(key, modifiers)
            || (modifiers.control_key()
                && !modifiers.super_key()
                && matches!(key, Key::Character(_))))
}

fn is_terminal_force_interrupt_key(key: &Key, modifiers: ModifiersState) -> bool {
    modifiers.control_key()
        && !modifiers.shift_key()
        && !modifiers.alt_key()
        && !modifiers.super_key()
        && matches!(key, Key::Named(NamedKey::Pause | NamedKey::Cancel))
}

fn terminal_key_action(
    event: &winit::event::KeyEvent,
    modifiers: ModifiersState,
    modes: cshell_terminal::TerminalModes,
    broadcast: bool,
) -> Option<InputAction> {
    desktop_key_action(
        DesktopKeyInput {
            key: &event.logical_key,
            text: event.text.as_deref(),
            pressed: event.state == ElementState::Pressed,
            repeated: event.repeat,
        },
        modifiers,
        modes,
        broadcast,
    )
}

struct DesktopKeyInput<'a> {
    key: &'a Key,
    text: Option<&'a str>,
    pressed: bool,
    repeated: bool,
}

fn desktop_key_action(
    event: DesktopKeyInput<'_>,
    modifiers: ModifiersState,
    modes: cshell_terminal::TerminalModes,
    broadcast: bool,
) -> Option<InputAction> {
    let pressed = event.pressed;
    if is_terminal_force_interrupt_key(event.key, modifiers) {
        return pressed.then_some(InputAction::Control(
            cshell_domain::ControlAction::Interrupt,
        ));
    }
    let report_events =
        broadcast || modes.kitty_enabled(cshell_terminal::TerminalModes::KITTY_REPORT_EVENTS);
    let report_all =
        broadcast || modes.kitty_enabled(cshell_terminal::TerminalModes::KITTY_REPORT_ALL_KEYS);
    if (!pressed && !report_events)
        || (!broadcast && modifiers.super_key() && modes.kitty_keyboard_flags == 0)
    {
        return None;
    }
    let modifiers = Modifiers {
        ctrl: modifiers.control_key(),
        alt: modifiers.alt_key(),
        shift: modifiers.shift_key(),
        super_key: modifiers.super_key(),
    };
    let code = match event.key {
        Key::Character(text)
            if modifiers.ctrl || modifiers.alt || modifiers.super_key || report_all =>
        {
            KeyCode::Character(
                if broadcast && !modifiers.ctrl && !modifiers.alt && !modifiers.super_key {
                    event.text.unwrap_or(text.as_str()).to_owned()
                } else {
                    text.to_string()
                },
            )
        }
        Key::Character(_) if pressed => {
            return event
                .text
                .filter(|text| !text.is_empty())
                .map(|text| InputAction::Text(text.to_string()));
        }
        Key::Named(NamedKey::Space) => KeyCode::Character(" ".into()),
        Key::Named(NamedKey::Home) => KeyCode::Home,
        Key::Named(NamedKey::End) => KeyCode::End,
        Key::Named(NamedKey::Insert) => KeyCode::Insert,
        Key::Named(NamedKey::Delete) => KeyCode::Delete,
        Key::Named(NamedKey::PageUp) => KeyCode::PageUp,
        Key::Named(NamedKey::PageDown) => KeyCode::PageDown,
        Key::Named(NamedKey::Enter) => KeyCode::Enter,
        Key::Named(NamedKey::Tab) => KeyCode::Tab,
        Key::Named(NamedKey::Backspace) => KeyCode::Backspace,
        Key::Named(NamedKey::Escape) => KeyCode::Escape,
        Key::Named(NamedKey::ArrowUp) => KeyCode::ArrowUp,
        Key::Named(NamedKey::ArrowDown) => KeyCode::ArrowDown,
        Key::Named(NamedKey::ArrowLeft) => KeyCode::ArrowLeft,
        Key::Named(NamedKey::ArrowRight) => KeyCode::ArrowRight,
        Key::Named(named) => KeyCode::Function(function_key_number(*named)?),
        _ => return None,
    };
    Some(InputAction::Key(KeyEvent {
        code,
        modifiers,
        pressed,
        repeated: event.repeated,
    }))
}

const fn function_key_number(key: NamedKey) -> Option<u8> {
    match key {
        NamedKey::F1 => Some(1),
        NamedKey::F2 => Some(2),
        NamedKey::F3 => Some(3),
        NamedKey::F4 => Some(4),
        NamedKey::F5 => Some(5),
        NamedKey::F6 => Some(6),
        NamedKey::F7 => Some(7),
        NamedKey::F8 => Some(8),
        NamedKey::F9 => Some(9),
        NamedKey::F10 => Some(10),
        NamedKey::F11 => Some(11),
        NamedKey::F12 => Some(12),
        NamedKey::F13 => Some(13),
        NamedKey::F14 => Some(14),
        NamedKey::F15 => Some(15),
        NamedKey::F16 => Some(16),
        NamedKey::F17 => Some(17),
        NamedKey::F18 => Some(18),
        NamedKey::F19 => Some(19),
        NamedKey::F20 => Some(20),
        NamedKey::F21 => Some(21),
        NamedKey::F22 => Some(22),
        NamedKey::F23 => Some(23),
        NamedKey::F24 => Some(24),
        _ => None,
    }
}

fn log_scrollbar_rect(rect: egui::Rect) -> egui::Rect {
    egui::Rect::from_min_max(
        egui::pos2((rect.max.x - 12.0).max(rect.min.x), rect.min.y),
        rect.max,
    )
}

fn draw_log_scrollbar(
    ui: &mut egui::Ui,
    terminal_rect: &mut egui::Rect,
    state: LogScrollbarState,
) -> Option<LogScrollbarAction> {
    const WIDTH: f32 = 12.0;
    const MIN_THUMB: f32 = 24.0;
    if terminal_rect.width() <= WIDTH || terminal_rect.height() <= 0.0 {
        return None;
    }
    let track = log_scrollbar_rect(*terminal_rect);
    terminal_rect.max.x -= WIDTH;
    let first = state.first_line_id.max(1);
    let total = state
        .total_line_count
        .saturating_sub(first)
        .saturating_add(1)
        .max(1);
    let visible_fraction = (f64::from(state.viewport_rows) / total as f64).clamp(0.03, 1.0);
    let thumb_height = (track.height() * visible_fraction as f32)
        .max(MIN_THUMB)
        .min(track.height());
    let progress = if state.follow_tail || total <= 1 {
        1.0
    } else {
        (state.top_line_id.saturating_sub(first) as f64 / total.saturating_sub(1) as f64)
            .clamp(0.0, 1.0) as f32
    };
    let thumb_top = track.top() + (track.height() - thumb_height) * progress;
    let thumb = egui::Rect::from_min_size(
        egui::pos2(track.left() + 2.0, thumb_top),
        egui::vec2(WIDTH - 4.0, thumb_height),
    );
    ui.painter()
        .rect_filled(track, 0.0, egui::Color32::from_black_alpha(70));
    ui.painter()
        .rect_filled(thumb, 2.0, egui::Color32::from_gray(130));
    let response = ui.interact(
        track,
        ui.make_persistent_id("cshell-log-scrollbar"),
        egui::Sense::click_and_drag(),
    );
    if !(response.clicked() || response.dragged()) {
        return None;
    }
    let pointer = response.interact_pointer_pos()?;
    let progress = ((pointer.y - track.top()) / track.height()).clamp(0.0, 1.0);
    Some(match log_scrollbar_action(progress, total) {
        LogScrollbarAction::JumpTo(line) => {
            LogScrollbarAction::JumpTo(first.saturating_add(line - 1))
        }
        action => action,
    })
}

fn log_scrollbar_action(progress: f32, total_line_count: u64) -> LogScrollbarAction {
    let progress = progress.clamp(0.0, 1.0);
    if progress >= 0.999 {
        return LogScrollbarAction::FollowTail;
    }
    let total = total_line_count.max(1);
    let line_id = 1 + (f64::from(progress) * total.saturating_sub(1) as f64).round() as u64;
    LogScrollbarAction::JumpTo(line_id)
}

fn initialize_renderer(
    window: Arc<Window>,
    prefer_software: bool,
) -> Result<WindowRenderer, Box<dyn Error>> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    if prefer_software {
        match runtime.block_on(WindowRenderer::new_software(Arc::clone(&window))) {
            Ok(renderer) => return Ok(renderer),
            Err(error) => tracing::warn!(%error, "software window adapter unavailable"),
        }
    }
    Ok(runtime.block_on(WindowRenderer::new(window))?)
}

type TransferredTabViews = std::collections::BTreeMap<
    cshell_domain::TabId,
    (
        CachedTabView,
        Option<DesktopDaemonConnection>,
        Option<(SessionId, SessionLocalTarget)>,
    ),
>;

#[derive(Default)]
struct DesktopWindows {
    primary: DesktopApp,
    others: std::collections::BTreeMap<WindowId, DesktopApp>,
    unavailable_windows: std::collections::BTreeSet<cshell_domain::WorkspaceWindowId>,
}

impl DesktopWindows {
    fn absorb(
        &mut self,
        document: cshell_domain::WorkspaceDocument,
        sessions: std::collections::BTreeMap<cshell_domain::TabId, SessionId>,
    ) {
        self.primary
            .session_local_programs
            .retain(|id, _| sessions.values().any(|session| session == id));
        if self.primary.workspace.document != document
            || self.primary.workspace.sessions != sessions
        {
            self.primary.workspace.document.clone_from(&document);
            self.primary.workspace.sessions.clone_from(&sessions);
            self.primary.refresh_workspace_tabs();
            if let Some(window) = &self.primary.window {
                window.request_redraw();
            }
        }
        for child in self.others.values_mut() {
            child
                .session_local_programs
                .retain(|id, _| sessions.values().any(|session| session == id));
            if child.workspace.document != document || child.workspace.sessions != sessions {
                child.workspace.document.clone_from(&document);
                child.workspace.sessions.clone_from(&sessions);
                child.refresh_workspace_tabs();
                if let Some(window) = &child.window {
                    window.request_redraw();
                }
            }
        }
    }

    fn distribute_views(&mut self, mut views: TransferredTabViews) {
        for app in std::iter::once(&mut self.primary).chain(self.others.values_mut()) {
            let tabs = views
                .keys()
                .copied()
                .filter(|tab| app.workspace.window_of_tab(*tab) == Some(app.workspace.window_id))
                .collect::<Vec<_>>();
            for tab in tabs {
                if app.current_workspace_tab == Some(tab) {
                    let (_, idle) = app.take_tab_for_transfer(tab);
                    if let Some(idle) = idle {
                        idle.retire();
                    }
                }
                if let Some((view, connection, local_target)) = views.remove(&tab) {
                    app.cached_tab_views.insert(tab, view);
                    if let Some(connection) = connection {
                        app.pane_daemons.insert(tab, connection);
                    }
                    if let Some((session, target)) = local_target {
                        app.session_local_programs.insert(session, target);
                    }
                }
            }
            if let Some(active) = app.workspace.active() {
                app.activate_workspace_tab(active);
            } else {
                app.refresh_workspace_tabs();
            }
        }
        // A native window may be unavailable. Retiring a view leaves its daemon
        // process alive; the saved layout/runtime identity stays available.
        for (_, (_, connection, _)) in views {
            if let Some(connection) = connection {
                connection.retire();
            }
        }
    }

    fn transfer_group(
        &mut self,
        event_loop: &ActiveEventLoop,
        source_id: WindowId,
        tabs: Vec<cshell_domain::TabId>,
    ) {
        let source = if self
            .primary
            .window
            .as_ref()
            .is_some_and(|w| w.id() == source_id)
        {
            &mut self.primary
        } else if let Some(child) = self.others.get_mut(&source_id) {
            child
        } else {
            return;
        };
        let mut views = std::collections::BTreeMap::new();
        for tab in tabs {
            let local_target = source.take_session_local_target(tab);
            let (view, connection) = source.take_tab_for_transfer(tab);
            views.insert(tab, (view, connection, local_target));
        }
        let document = source.workspace.document.clone();
        let sessions = source.workspace.sessions.clone();
        self.absorb(document, sessions);
        self.reconcile(event_loop);
        self.distribute_views(views);
        self.absorb(
            self.primary.workspace.document.clone(),
            self.primary.workspace.sessions.clone(),
        );
    }

    fn apply_recovery(&mut self, event_loop: &ActiveEventLoop) {
        let Some(connection) = self.primary.workspace_connection.clone() else {
            return;
        };
        let Some(receipt) = connection.view().restored else {
            return;
        };
        if receipt.plan.before != self.primary.workspace.document
            || receipt.plan.validate().is_err()
            || std::iter::once(&self.primary)
                .chain(self.others.values())
                .any(|app| {
                    app.workspace.pending_launch.is_some()
                        || app.closing_workspace_tab.is_some()
                        || !app.pending_close_tabs.is_empty()
                })
        {
            self.primary.workspace_layout_error = Some(
                "布局已提交，但本地状态改变；自动保存保持暂停，请明确重新读取并再次预览".into(),
            );
            return;
        }
        if !connection.adopt(&receipt) {
            return;
        }
        if let Some(sync) = &self.primary.sync_input {
            let mut sync = sync
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            sync.disarm(cshell_application::SyncInputDisarmReason::SourceUnavailable);
            for window in &receipt.plan.before.windows {
                sync.remove_window(window.id);
            }
        }
        let mut sessions = self.primary.workspace.sessions.clone();
        sessions.retain(|tab, _| receipt.plan.retain_tabs.contains(tab));
        let mut views = std::collections::BTreeMap::new();
        for app in std::iter::once(&mut self.primary).chain(self.others.values_mut()) {
            let tabs = app
                .workspace
                .document
                .bindings
                .iter()
                .map(|b| b.tab_id)
                .filter(|tab| app.workspace.window_of_tab(*tab) == Some(app.workspace.window_id))
                .collect::<Vec<_>>();
            for tab in tabs {
                let local_target = app.take_session_local_target(tab);
                let (view, connection) = app.take_tab_for_transfer(tab);
                if receipt.plan.retain_tabs.contains(&tab) {
                    views.insert(tab, (view, connection, local_target));
                } else if let Some(connection) = connection {
                    connection.retire();
                }
            }
            if let Some(connection) = app.daemon.take() {
                connection.retire();
            }
            if let Some(connection) = app.closing_daemon.take() {
                connection.retire();
            }
            for (_, connection) in std::mem::take(&mut app.pane_daemons) {
                connection.retire();
            }
            for (_, connection) in std::mem::take(&mut app.sync_daemons) {
                connection.retire();
            }
            app.workspace.document = receipt.snapshot.document.clone();
            app.workspace.sessions = sessions.clone();
            app.workspace.pending_launch = None;
            app.workspace.writable = true;
            app.workspace_loaded = true;
            app.current_workspace_tab = None;
            app.pending_tab = None;
            app.pending_paste = None;
            app.pending_terminal_context = None;
            app.pending_preferred_local_shell = None;
            app.pending_launch_local_program = None;
            app.session_local_programs
                .retain(|id, _| sessions.values().any(|session| session == id));
            app.closing_workspace_tab = None;
            app.terminate_connection_id = None;
            app.pending_close_tabs.clear();
            app.pending_batch_close_confirm = None;
            app.view_model.confirm_batch_close = None;
            app.view_model.disconnected_tabs.clear();
            app.cached_tab_views.clear();
            app.workspace_layout_error = None;
            app.last_sync_view = None;
            app.terminal_surface = Default::default();
            app.terminal_decorations = Default::default();
            app.terminal_clipboard = terminal_clipboard::State::default();
            app.log_surface = None;
            app.terminal_scrollback = false;
            app.log_decorations = Default::default();
            app.view_model.daemon_connected = false;
            app.view_model.discovered_local_shell_supported = None;
            app.view_model.can_reconnect_ssh = false;
            app.view_model.selected = None;
        }
        if !receipt
            .snapshot
            .document
            .windows
            .iter()
            .any(|w| w.id == self.primary.workspace.window_id)
        {
            self.primary.workspace.window_id = receipt.snapshot.document.windows[0].id;
        }
        self.unavailable_windows.clear();
        self.reconcile(event_loop);
        self.distribute_views(views);
        self.absorb(self.primary.workspace.document.clone(), sessions);
        self.primary.refresh_workspace_tabs();
    }

    fn reconcile(&mut self, event_loop: &ActiveEventLoop) {
        if !self.primary.workspace_loaded {
            return;
        }
        let obsolete = self
            .others
            .iter()
            .filter(|(_, child)| {
                !self
                    .primary
                    .workspace
                    .document
                    .windows
                    .iter()
                    .any(|w| w.id == child.workspace.window_id)
            })
            .map(|(id, _)| *id)
            .collect::<Vec<_>>();
        for id in obsolete {
            if let Some(child) = self.others.remove(&id) {
                Self::retire_child(child);
            }
        }
        let windows = self.primary.workspace.document.windows.clone();
        for layout in windows {
            if layout.id == self.primary.workspace.window_id
                || self.unavailable_windows.contains(&layout.id)
                || self
                    .others
                    .values()
                    .any(|child| child.workspace.window_id == layout.id)
            {
                continue;
            }
            let mut child = DesktopApp {
                accesskit_proxy: self.primary.accesskit_proxy.clone(),
                display_settings_path: self.primary.display_settings_path.clone(),
                saved_font_pixels: self.primary.saved_font_pixels,
                workbench_settings_path: self.primary.workbench_settings_path.clone(),
                opened_sessions: self.primary.opened_sessions.clone(),
                ssh_tab_states: self.primary.ssh_tab_states.clone(),
                workspace: workspace_model::DesktopWorkspace {
                    document: self.primary.workspace.document.clone(),
                    sessions: self.primary.workspace.sessions.clone(),
                    pending_launch: None,
                    writable: self.primary.workspace.writable,
                    window_id: layout.id,
                },
                workspace_loaded: true,
                workspace_connection: self.primary.workspace_connection.clone(),
                secondary_window: true,
                daemon_config: self.primary.daemon_config.clone(),
                terminal_policy_panel: self.primary.terminal_policy_panel.fork(),
                sync_input: self.primary.sync_input.clone(),
                host_groups: self.primary.host_groups.clone(),
                tasks: self.primary.tasks.clone(),
                ..DesktopApp::default()
            };
            child.view_model.terminal_font_pixels = self.primary.view_model.terminal_font_pixels;
            let preferred_layout = self
                .primary
                .workbench_settings_path
                .as_deref()
                .map(workbench_settings::read)
                .unwrap_or_else(|| {
                    cshell_ui::workbench_layout::Layout::capture(&self.primary.view_model)
                });
            preferred_layout.apply(&mut child.view_model);
            child.saved_workbench_layout = Some(preferred_layout);
            if let Some(config) = &child.daemon_config {
                child.daemon = DesktopDaemonConnection::start_idle(config.clone()).ok();
                child.profiles = DesktopProfileConnection::start(config.clone()).ok();
                child.sftp = DesktopSftpConnection::start(config.clone()).ok();
                child.clipboard =
                    clipboard_connection::DesktopClipboardConnection::start(config.clone()).ok();
                child.clipboard_policy =
                    clipboard_policy::DesktopClipboardPolicy::start(config.clone()).ok();
            }
            child.terminal_search = TerminalSearchWorker::start().ok();
            child.log_reflow = LogReflowWorker::start().ok();
            child.refresh_workspace_tabs();
            child.resumed(event_loop);
            if let Some(tab) = child.workspace.active() {
                child.activate_workspace_tab(tab);
            }
            if self
                .primary
                .window_e2e
                .as_ref()
                .is_some_and(window_e2e::WindowE2e::multi_window)
            {
                child
                    .terminal_surface
                    .submit_snapshot(Arc::new(visual_corpus::snapshot()));
                if let Some(window) = &child.window {
                    window.request_redraw();
                }
            }
            if let Some(id) = child.window.as_ref().map(|w| w.id()) {
                self.others.insert(id, child);
            } else {
                self.unavailable_windows.insert(layout.id);
                let detail =
                    format!("Window {layout:?} could not be created; saved layout retained");
                self.primary.workspace_layout_error = Some(detail.clone());
                self.primary.view_model.workspace_status = detail.clone();
                if let Some(e2e) = &mut self.primary.window_e2e {
                    e2e.fail(detail);
                }
                if let Some(window) = &self.primary.window {
                    window.request_redraw();
                }
            }
        }
        self.publish_available();
    }

    fn publish_available(&mut self) {
        let busy = std::iter::once(&self.primary)
            .chain(self.others.values())
            .any(|app| {
                app.workspace.pending_launch.is_some()
                    || app.closing_workspace_tab.is_some()
                    || !app.pending_close_tabs.is_empty()
            });
        let mut available = Vec::new();
        if self.primary.window.is_some() {
            available.push(self.primary.workspace.window_id);
        }
        available.extend(self.others.values().map(|child| child.workspace.window_id));
        for app in std::iter::once(&mut self.primary).chain(self.others.values_mut()) {
            app.workspace_runtime_busy = busy;
            if app.view_model.available_windows != available {
                app.view_model.available_windows.clone_from(&available);
                if let Some(window) = &app.window {
                    window.request_redraw();
                }
            }
        }
    }

    fn transfer(
        &mut self,
        source_id: WindowId,
        tab: cshell_domain::TabId,
        target_id: cshell_domain::WorkspaceWindowId,
    ) {
        let source = if self
            .primary
            .window
            .as_ref()
            .is_some_and(|w| w.id() == source_id)
        {
            &mut self.primary
        } else if let Some(child) = self.others.get_mut(&source_id) {
            child
        } else {
            return;
        };
        let local_target = source.take_session_local_target(tab);
        let (view, connection) = source.take_tab_for_transfer(tab);
        let next = source.workspace.active();
        if let Some(next) = next {
            source.activate_workspace_tab(next);
        } else {
            source.refresh_workspace_tabs();
        }
        let document = source.workspace.document.clone();
        let sessions = source.workspace.sessions.clone();
        self.absorb(document, sessions);
        let target = if self.primary.workspace.window_id == target_id {
            Some(&mut self.primary)
        } else {
            self.others
                .values_mut()
                .find(|child| child.workspace.window_id == target_id)
        };
        if let Some(target) = target {
            target.cached_tab_views.insert(tab, view);
            if let Some(connection) = connection {
                target.pane_daemons.insert(tab, connection);
            }
            if let Some((session, local)) = local_target {
                target.session_local_programs.insert(session, local);
            }
            target.activate_workspace_tab(tab);
            if let Some(window) = &target.window {
                window.request_redraw();
            }
        }
    }

    fn retire_child(mut child: DesktopApp) {
        if let Some(sync) = &child.sync_input {
            sync.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove_window(child.workspace.window_id);
        }
        if let Some(connection) = child.daemon.take() {
            connection.retire();
        }
        if let Some(connection) = child.closing_daemon.take() {
            connection.retire();
        }
        for (_, connection) in std::mem::take(&mut child.pane_daemons) {
            connection.retire();
        }
        for (_, connection) in std::mem::take(&mut child.sync_daemons) {
            connection.retire();
        }
    }
}

impl DesktopApp {
    fn ssh_drop_target_info(
        &self,
        drop_tab: Option<cshell_domain::TabId>,
        sftp_session: Option<SessionId>,
    ) -> (
        Option<SessionId>,
        Option<cshell_domain::SftpVerification>,
        Option<String>,
    ) {
        let drop_source = if drop_tab == self.current_workspace_tab {
            sftp_session.filter(|_| self.view_model.can_disconnect_ssh)
        } else {
            drop_tab.and_then(|tab| {
                (self.view_model.ssh_tab_states.get(&tab).copied()
                    == Some(cshell_ui::SshConnectionState::Connected)
                    && !self.view_model.ssh_control_busy)
                    .then(|| self.tab_running_session(tab))
                    .flatten()
            })
        };
        let drop_profile = drop_tab
            .and_then(|tab| {
                self.workspace
                    .document
                    .bindings
                    .iter()
                    .find(|b| b.tab_id == tab)
                    .and_then(|b| b.profile_id)
            })
            .or_else(|| drop_source.and_then(|s| self.daemon.as_ref()?.session_profile(s)));
        let verification = drop_profile.and_then(|id| {
            self.profiles
                .as_ref()?
                .view()
                .catalog?
                .ssh_connections
                .into_iter()
                .find(|p| p.profile_id == id)?
                .options
                .sftp_verification
        });
        let drop_route = drop_source.and_then(|id| {
            let tab = drop_tab?;
            (self.workspace.sessions.get(&tab) == Some(&id)).then_some(())?;
            self.view_model.ssh_routes.get(&tab).cloned()
        });
        (drop_source, verification, drop_route)
    }

    fn focus_split_pane_for_pointer(
        &mut self,
        position: winit::dpi::PhysicalPosition<f64>,
        scale: f32,
    ) -> bool {
        if scale <= 0.0 {
            return true;
        }
        let logical = egui::pos2(position.x as f32 / scale, position.y as f32 / scale);
        if let Some(pane) = self
            .view_model
            .pane_views
            .iter()
            .find(|p| p.rect.contains(logical))
            .cloned()
            && let Some(tab) = pane.tab_id
            && Some(tab) != self.current_workspace_tab
        {
            self.activate_workspace_tab(tab);
            if self.current_workspace_tab != Some(tab) {
                return false;
            }
            let viewport = TerminalViewport::from_logical_rect(pane.rect, scale);
            self.terminal_viewport = Some(viewport);
            if let Some(renderer) = &self.renderer {
                self.viewport_rows = renderer.viewport_rows(viewport);
            }
        }
        true
    }

    fn take_session_local_target(
        &mut self,
        tab: cshell_domain::TabId,
    ) -> Option<(SessionId, SessionLocalTarget)> {
        let session = self.workspace.sessions.get(&tab).copied()?;
        let target = self.session_local_programs.remove(&session)?;
        Some((session, target))
    }

    fn take_tab_for_transfer(
        &mut self,
        tab: cshell_domain::TabId,
    ) -> (CachedTabView, Option<DesktopDaemonConnection>) {
        if self.current_workspace_tab != Some(tab) {
            let connection = self.pane_daemons.remove(&tab).and_then(|connection| {
                if self.is_active_close_connection(connection.id()) {
                    self.retire_or_keep_closing_daemon(connection);
                    None
                } else {
                    Some(connection)
                }
            });
            return (
                self.cached_tab_views.remove(&tab).unwrap_or_default(),
                connection,
            );
        }
        if let Some(window) = &self.window {
            terminal_ime::disable(window, self.egui_state.as_mut());
            self.terminal_ime.cancel();
        }
        self.current_workspace_tab = None;
        self.pending_tab = None;
        self.pending_paste = None;
        self.terminal_selecting = false;
        self.terminal_clipboard.menu = None;
        self.view_model.selected = None;
        self.view_model.daemon_connected = false;
        self.view_model.can_reconnect_ssh = false;
        let view = CachedTabView {
            reading: std::mem::take(&mut self.terminal_reading),
            clipboard: std::mem::take(&mut self.terminal_clipboard),
            surface: std::mem::take(&mut self.terminal_surface),
            decorations: std::mem::take(&mut self.terminal_decorations),
            log_surface: self.log_surface.take(),
            terminal_scrollback: self.terminal_scrollback,
            log_decorations: std::mem::take(&mut self.log_decorations),
            query: std::mem::take(&mut self.terminal_search_query),
            options: std::mem::take(&mut self.terminal_search_options),
            search_open: self.terminal_search_open,
            last_log_page: self.submitted_log_page.take(),
        };
        self.terminal_search_open = false;
        let connection = self.daemon.take().and_then(|connection| {
            if self.is_active_close_connection(connection.id()) {
                self.retire_or_keep_closing_daemon(connection);
                None
            } else {
                Some(connection)
            }
        });
        (view, connection)
    }
}

impl ApplicationHandler<DesktopEvent> for DesktopWindows {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        self.primary.resumed(event_loop);
        self.reconcile(event_loop);
    }
    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: DesktopEvent) {
        let DesktopEvent::AccessKit(ref access) = event;
        for app in std::iter::once(&mut self.primary).chain(self.others.values_mut()) {
            if let Some(window) = &mut app.sftp_window
                && window.window.id() == access.window_id
            {
                window.accesskit(event);
                return;
            }
        }
        if self
            .primary
            .window
            .as_ref()
            .is_some_and(|w| w.id() == access.window_id)
        {
            self.primary.user_event(event_loop, event);
        } else if let Some(child) = self.others.get_mut(&access.window_id) {
            child.user_event(event_loop, event);
        }
    }
    fn window_event(&mut self, event_loop: &ActiveEventLoop, id: WindowId, event: WindowEvent) {
        for app in std::iter::once(&mut self.primary).chain(self.others.values_mut()) {
            if app
                .sftp_window
                .as_ref()
                .is_some_and(|window| window.window.id() == id)
            {
                app.sftp_window_event(event_loop, event);
                return;
            }
        }
        let font_before = if self
            .primary
            .window
            .as_ref()
            .is_some_and(|window| window.id() == id)
        {
            self.primary.view_model.terminal_font_pixels
        } else {
            self.others
                .get(&id)
                .and_then(|app| app.view_model.terminal_font_pixels)
        };
        if matches!(event, WindowEvent::CloseRequested)
            && !self.primary.window.as_ref().is_some_and(|w| w.id() == id)
            && self
                .primary
                .workspace_connection
                .as_ref()
                .is_some_and(|c| c.view().paused)
        {
            self.primary.view_model.input_warning =
                Some("工作区恢复期间暂停关闭布局窗口；请完成恢复，或从菜单退出应用".into());
            return;
        }
        if self.primary.window.as_ref().is_some_and(|w| w.id() == id) {
            self.primary.window_event(event_loop, id, event);
            if let Some(tabs) = self.primary.transfer_group_to.take() {
                self.transfer_group(event_loop, id, tabs);
            } else if let Some((tab, target)) = self.primary.transfer_to.take() {
                self.transfer(id, tab, target);
            } else {
                self.absorb(
                    self.primary.workspace.document.clone(),
                    self.primary.workspace.sessions.clone(),
                );
            }
        } else if matches!(event, WindowEvent::CloseRequested) {
            if let Some(mut child) = self.others.remove(&id) {
                let window_id = child.workspace.window_id;
                if child.workspace.close_window(window_id) {
                    let document = child.workspace.document.clone();
                    let sessions = child.workspace.sessions.clone();
                    Self::retire_child(child);
                    self.absorb(document, sessions);
                    self.publish_available();
                } else {
                    self.others.insert(id, child);
                }
            }
        } else if let Some(child) = self.others.get_mut(&id) {
            child.window_event(event_loop, id, event);
            if child.terminal_frame_presented
                && let Some(e2e) = &mut self.primary.window_e2e
                && e2e.note_secondary_presented()
                && let Some(window) = &self.primary.window
            {
                window.focus_window();
                window.request_redraw();
            }
            let transfer = child.transfer_to.take();
            let group_transfer = child.transfer_group_to.take();
            let document = child.workspace.document.clone();
            let sessions = child.workspace.sessions.clone();
            if let Some(tabs) = group_transfer {
                self.transfer_group(event_loop, id, tabs);
            } else if let Some((tab, target)) = transfer {
                self.transfer(id, tab, target);
            } else {
                self.absorb(document, sessions);
            }
        }
        let font_after = if self
            .primary
            .window
            .as_ref()
            .is_some_and(|window| window.id() == id)
        {
            self.primary.view_model.terminal_font_pixels
        } else {
            self.others
                .get(&id)
                .and_then(|app| app.view_model.terminal_font_pixels)
        };
        if font_after.is_some() && font_after != font_before {
            for app in std::iter::once(&mut self.primary).chain(self.others.values_mut()) {
                if app.view_model.terminal_font_pixels != font_after {
                    app.view_model.terminal_font_pixels = font_after;
                    if let Some(window) = &app.window {
                        window.request_redraw();
                    }
                }
            }
        }
        if std::iter::once(&mut self.primary)
            .chain(self.others.values_mut())
            .map(|app| std::mem::take(&mut app.retry_workspace_windows))
            .filter(|requested| *requested)
            .count()
            > 0
        {
            self.unavailable_windows.clear();
            self.primary.workspace_layout_error = None;
        }
        self.reconcile(event_loop);
    }
    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        self.apply_recovery(event_loop);
        self.primary.about_to_wait(event_loop);
        self.absorb(
            self.primary.workspace.document.clone(),
            self.primary.workspace.sessions.clone(),
        );
        self.reconcile(event_loop);
        let ids: Vec<_> = self.others.keys().copied().collect();
        for id in ids {
            if let Some(child) = self.others.get_mut(&id) {
                child.about_to_wait(event_loop);
                let document = child.workspace.document.clone();
                let sessions = child.workspace.sessions.clone();
                self.absorb(document, sessions);
            }
        }
        let now = std::time::Instant::now();
        let delay = if self.primary.view_model.daemon_connected
            || self
                .others
                .values()
                .any(|child| child.view_model.daemon_connected)
        {
            16
        } else {
            100
        };
        let mut deadline = now + std::time::Duration::from_millis(delay);
        for app in std::iter::once(&self.primary).chain(self.others.values()) {
            deadline = app.next_wake_deadline(deadline);
        }
        event_loop.set_control_flow(ControlFlow::WaitUntil(deadline));
    }
}

fn main() -> Result<(), Box<dyn Error>> {
    let arguments: Vec<_> = std::env::args_os().skip(1).collect();
    if matches!(arguments.as_slice(), [value] if value == "--version" || value == "-V") {
        println!("cshell-gui {}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }
    diagnostics::install();
    run()
}

fn run() -> Result<(), Box<dyn Error>> {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .init();
    let event_loop = EventLoop::<DesktopEvent>::with_user_event().build()?;
    event_loop.set_control_flow(ControlFlow::Wait);
    let arguments: Vec<_> = std::env::args().collect();
    let show_visual_corpus = arguments
        .iter()
        .any(|argument| argument == visual_corpus::ARGUMENT);
    let show_log_corpus = arguments
        .iter()
        .any(|argument| argument == visual_corpus::LOG_ARGUMENT);
    let show_session_log = arguments
        .iter()
        .any(|argument| argument == SESSION_LOG_ARGUMENT);
    let multi_window_e2e = arguments
        .iter()
        .any(|argument| argument == window_e2e::MULTI_ARGUMENT);
    let run_window_e2e = multi_window_e2e
        || arguments
            .iter()
            .any(|argument| argument == window_e2e::ARGUMENT);
    let daemon_config = if show_visual_corpus || show_log_corpus || run_window_e2e {
        None
    } else {
        DesktopConnectionConfig::from_env()?
    };
    // One lease per GUI process, independent of tabs and secondary windows.
    let _desktop_lifetime = daemon_config
        .as_ref()
        .map(daemon_connection::DesktopDaemonLifetime::start)
        .transpose()?;
    let profiles = daemon_config
        .clone()
        .map(DesktopProfileConnection::start)
        .transpose()?;
    let sftp = daemon_config
        .clone()
        .map(DesktopSftpConnection::start)
        .transpose()?;
    let clipboard = daemon_config
        .clone()
        .map(clipboard_connection::DesktopClipboardConnection::start)
        .transpose()?;
    let workspace_connection = daemon_config
        .clone()
        .map(|config| workspace_connection::WorkspaceConnection::start(config).map(Arc::new))
        .transpose()?;
    let clipboard_policy = daemon_config
        .clone()
        .map(clipboard_policy::DesktopClipboardPolicy::start)
        .transpose()?;
    let workspace_config = daemon_config.map(|config| config.with_log_pages(true));
    let host_groups = workspace_config
        .as_ref()
        .map(|config| {
            host_group_connection::HostGroupConnection::start(config.clone()).map(Arc::new)
        })
        .transpose()?;
    let sync_input = workspace_config.as_ref().map(|config| {
        Arc::new(std::sync::Mutex::new(sync_input::DesktopSyncInput::start(
            config.clone(),
        )))
    });
    let tasks = workspace_config
        .as_ref()
        .map(|config| task_connection::TaskConnection::start(config.clone()).map(Arc::new))
        .transpose()?;
    let mut app = DesktopApp {
        accesskit_proxy: Some(event_loop.create_proxy()),
        workspace_config,
        sync_input,
        host_groups,
        tasks,
        workspace_connection,
        profiles,
        sftp,
        clipboard,
        clipboard_policy,
        terminal_search: Some(TerminalSearchWorker::start()?),
        ..DesktopApp::default()
    };
    if !show_visual_corpus && !show_log_corpus && !run_window_e2e {
        let (path, pixels) = display_settings::load();
        terminal_clipboard_settings::initialize();
        command_center::initialize();
        app.display_settings_path = path;
        app.saved_font_pixels = Some(pixels);
        app.view_model.terminal_font_pixels = Some(pixels);
        let (path, layout) = workbench_settings::load();
        app.workbench_settings_path = path;
        layout.apply(&mut app.view_model);
        app.saved_workbench_layout = Some(layout);
    }
    if show_visual_corpus {
        let snapshot = Arc::new(visual_corpus::snapshot());
        app.view_model.daemon_status_detail = "visual corpus: terminal-unicode-v1".to_owned();
        app.view_model.terminal_generation = Some(snapshot.generation);
        app.terminal_surface.submit_snapshot(snapshot);
    }
    if show_log_corpus {
        let mut log_surface = LogSurfaceModel::default();
        log_surface.submit_page(visual_corpus::log_page())?;
        app.view_model.daemon_status_detail = "log corpus: terminal-unicode-v1".to_owned();
        app.log_surface = Some(log_surface);
        app.log_reflow = Some(LogReflowWorker::start()?);
    } else if show_session_log {
        app.view_model.daemon_status_detail = "session log: loading".to_owned();
        app.log_surface = Some(LogSurfaceModel::default());
        app.log_reflow = Some(LogReflowWorker::start()?);
    }
    if run_window_e2e {
        let e2e = window_e2e::WindowE2e::new_with_windows(multi_window_e2e);
        let mut log_surface = LogSurfaceModel::default();
        log_surface.submit_page(e2e.initial_page())?;
        app.view_model.daemon_status_detail = "automated log window E2E".to_owned();
        app.log_surface = Some(log_surface);
        app.log_reflow = Some(LogReflowWorker::start()?);
        app.window_e2e = Some(e2e);
        if multi_window_e2e {
            app.workspace_loaded = true;
            app.workspace.writable = true;
            let _created = app.workspace.new_window();
            app.refresh_workspace_tabs();
        }
    }
    let mut windows = DesktopWindows {
        primary: app,
        ..DesktopWindows::default()
    };
    event_loop.run_app(&mut windows)?;
    if let Some(e2e) = &windows.primary.window_e2e {
        e2e.finish()?;
    }
    Ok(())
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::field_reassign_with_default
)]
mod tests {
    use super::{
        LogScrollbarAction, PasteDecision, TERMINAL_MULTI_CLICK_INTERVAL, TerminalCellPoint,
        TerminalClickState, TerminalViewport, decide_terminal_paste, log_scrollbar_action,
        matches_terminal_paste_shortcut, paste_preview, register_terminal_click, terminal_point_at,
        truncate_utf8_bytes,
    };
    use std::time::{Duration, Instant};
    use winit::{
        dpi::PhysicalPosition,
        event::ElementState,
        keyboard::{Key, ModifiersState, NamedKey},
    };

    #[test]
    fn egui_animation_deadline_wakes_once_and_idle_output_clears_it() {
        let mut app = super::DesktopApp::default();
        let context = app.egui_context.clone();
        // Settle egui's initial font/layout repaint requests before scheduling
        // a delayed animation through the actual context output.
        for _ in 0..4 {
            let mut output = context.run_ui(Default::default(), |ui| {
                ui.label("Animation timer");
            });
            // This CPU scheduling test has no texture upload target.
            output.textures_delta.clear();
        }
        let delay = Duration::from_millis(50);
        let mut output = context.run_ui(
            egui::RawInput {
                predicted_dt: 0.03125,
                ..Default::default()
            },
            |ui| {
                ui.label("Animation timer");
                ui.ctx().request_repaint_after(delay);
            },
        );
        output.textures_delta.clear();
        // egui subtracts the predicted 31.25 ms frame time. Schedule its
        // returned delay rather than the widget's original 50 ms request.
        let output_delay = Duration::from_micros(18_750);
        assert_eq!(
            output.viewport_output[&egui::ViewportId::ROOT].repaint_delay,
            output_delay
        );
        let now = Instant::now();
        app.schedule_egui_repaint(&output, now);
        assert_eq!(
            app.next_wake_deadline(now + Duration::from_secs(1)),
            now + output_delay
        );
        assert!(!app.poll_egui_repaint(now + output_delay / 2));
        assert!(app.poll_egui_repaint(now + output_delay));
        assert!(!app.poll_egui_repaint(now + output_delay));

        let mut idle_output = context.run_ui(Default::default(), |ui| {
            ui.label("Animation timer");
        });
        idle_output.textures_delta.clear();
        assert_eq!(
            idle_output.viewport_output[&egui::ViewportId::ROOT].repaint_delay,
            Duration::MAX
        );
        app.schedule_egui_repaint(&output, now);
        app.schedule_egui_repaint(&idle_output, now);
        assert_eq!(app.egui_repaint_deadline, None);
        assert_eq!(app.next_wake_deadline(now + delay), now + delay);
    }

    #[test]
    fn startup_discards_old_tab_views_but_preserves_saved_layout_and_error_barrier() {
        let mut old = super::workspace_model::DesktopWorkspace::default();
        old.add(Some(cshell_domain::ProfileId::new()), "Old SSH".into())
            .unwrap();
        old.split(cshell_domain::SplitAxis::Horizontal).unwrap();
        old.new_window().unwrap();
        let saved = cshell_application::WorkspaceSnapshot {
            revision: 12,
            document: old.document,
        };
        for (snapshot, error) in [
            (Some(saved.clone()), None),
            (None, None),
            (None, Some("Storage unavailable".to_owned())),
        ] {
            let view = super::workspace_connection::WorkspaceView {
                ready: true,
                snapshot: snapshot.clone(),
                error: error.clone(),
                paused: error.is_some(),
                blocked: error.is_some(),
                ..Default::default()
            };
            let mut app = super::DesktopApp::default();
            app.initialize_workspace(&view);
            assert!(app.workspace_loaded);
            assert_eq!(app.workspace.writable, error.is_none());
            assert_eq!(app.workspace_layout_error, error);
            assert!(app.workspace.document.bindings.is_empty());
            assert_eq!(app.workspace.document.windows.len(), 1);
            assert!(app.workspace.sessions.is_empty());
            assert!(app.workspace.pending_launch.is_none());
            assert!(app.current_workspace_tab.is_none());
            assert!(app.view_model.tabs.is_empty());
            assert!(app.view_model.selected_tab.is_none());
            assert_eq!(view.snapshot, snapshot);
            assert!(cshell_application::validate_workspace(&app.workspace.document).is_ok());
        }
    }

    #[test]
    fn opened_session_scope_is_shared_by_windows_and_reset_by_restart() {
        use cshell_domain::SessionId;
        let old = SessionId::new();
        let current = SessionId::new();
        let peer = SessionId::new();
        let mut view = super::daemon_connection::DesktopDaemonView {
            sessions: Some(
                [old, current, peer]
                    .into_iter()
                    .map(|id| cshell_ipc::SessionSummary {
                        reconnecting: false,
                        session_id: id.as_uuid().as_bytes().to_vec(),
                        title: format!("{id:?}"),
                        ssh_target: Some(cshell_ipc::SessionSshTarget {
                            route: if id == current {
                                vec!["gateway".into(), "target".into()]
                            } else {
                                vec!["other".into()]
                            },
                            transport_generation: 0,
                        }),
                        ..Default::default()
                    })
                    .collect(),
            ),
            ..Default::default()
        };
        let mut primary = super::DesktopApp::default();
        primary.sync_opened_sessions(&view);
        assert!(primary.view_model.sessions.is_empty());
        let tab = primary.workspace.add(None, "Current".into()).unwrap();
        primary.workspace.sessions.insert(tab, current);
        primary.current_workspace_tab = Some(tab);
        primary.sync_opened_sessions(&view);
        assert_eq!(primary.ssh_route_for_tab(current), Some("gateway → target"));
        assert_eq!(primary.ssh_route_for_tab(peer), None);
        assert!(!primary.ssh_targets.contains_key(&old));
        assert_eq!(
            primary
                .view_model
                .sessions
                .iter()
                .map(|entry| entry.id)
                .collect::<Vec<_>>(),
            vec![current]
        );
        let mut child = super::DesktopApp {
            opened_sessions: primary.opened_sessions.clone(),
            ..Default::default()
        };
        view.session_id = Some(peer);
        child.sync_opened_sessions(&view);
        view.session_id = None;
        primary.sync_opened_sessions(&view);
        assert_eq!(primary.view_model.sessions.len(), 2);
        assert!(
            !primary
                .view_model
                .sessions
                .iter()
                .any(|entry| entry.id == old)
        );
        let mut restarted = super::DesktopApp::default();
        restarted.sync_opened_sessions(&view);
        assert!(
            restarted.view_model.sessions.is_empty(),
            "the opened-session scope must never persist across GUI runs"
        );
        view.closed_session = Some(current);
        primary.sync_opened_sessions(&view);
        assert_eq!(
            primary
                .view_model
                .sessions
                .iter()
                .map(|entry| entry.id)
                .collect::<Vec<_>>(),
            vec![peer]
        );
    }

    #[test]
    fn profile_theme_inheritance_updates_existing_tabs_without_changing_layout() {
        let mut app = super::DesktopApp::default();
        let folder = cshell_domain::FolderId::new();
        let profile = cshell_domain::ProfileId::new();
        let tab = app
            .workspace
            .add(Some(profile), "Saved".into())
            .unwrap_or_else(|| panic!("tab"));
        let record = cshell_domain::ProfileRecord {
            id: profile,
            name: "Saved".into(),
            kind: cshell_domain::ProfileKind::Local,
            folder_id: Some(folder),
            tags: Default::default(),
            favorite: false,
            terminal: Default::default(),
        };
        let mut view = super::profile_connection::DesktopProfileView {
            generation: 1,
            catalog: Some(super::profile_connection::DesktopProfileCatalog {
                themes: Vec::new(),
                revision: 1,
                defaults: Default::default(),
                folders: vec![cshell_domain::ProfileFolder {
                    id: folder,
                    name: "Light".into(),
                    parent_id: None,
                    terminal: cshell_domain::TerminalOverrides {
                        theme: Some("light".into()),
                        ..Default::default()
                    },
                }],
                profiles: vec![record],
                ssh_connections: vec![],
                local_connections: vec![],
            }),
            ..Default::default()
        };
        let original_layout = app.workspace.document.clone();
        assert!(app.update_profile_themes(&view));
        assert_eq!(
            app.theme_for_tab(Some(tab)),
            cshell_render::TerminalTheme::Light
        );
        assert!(!app.update_profile_themes(&view));
        view.generation += 1;
        view.catalog
            .as_mut()
            .unwrap_or_else(|| panic!("catalog"))
            .folders[0]
            .terminal
            .theme = Some("dark".into());
        assert!(app.update_profile_themes(&view));
        assert_eq!(
            app.theme_for_tab(Some(tab)),
            cshell_render::TerminalTheme::Dark
        );
        let palette = cshell_domain::TerminalPalette {
            foreground: [1, 2, 3],
            background: [4, 5, 6],
            cursor: [7, 8, 9],
            selection: [10, 11, 12],
            ansi: [[13, 14, 15]; 16],
        };
        view.generation += 1;
        let catalog = view.catalog.as_mut().unwrap_or_else(|| panic!("catalog"));
        catalog.themes.push(cshell_domain::ThemeRecord {
            name: "paper".into(),
            palette,
        });
        catalog.folders[0].terminal.theme = Some("paper".into());
        assert!(app.update_profile_themes(&view));
        assert_eq!(
            app.theme_for_tab(Some(tab)),
            cshell_render::TerminalTheme::Custom(palette)
        );
        view.generation += 1;
        let changed = view.catalog.as_mut().unwrap_or_else(|| panic!("catalog"));
        changed.themes[0].palette.foreground = [20, 30, 40];
        let expected = changed.themes[0].palette;
        assert!(app.update_profile_themes(&view));
        assert_eq!(
            app.theme_for_tab(Some(tab)),
            cshell_render::TerminalTheme::Custom(expected)
        );
        assert_eq!(app.workspace.document, original_layout);
    }

    #[test]
    fn pending_clone_keeps_launch_tab_selected_until_new_session_is_bound() {
        let mut app = super::DesktopApp::default();
        let source = app
            .workspace
            .add(None, "Source".into())
            .unwrap_or_else(|| panic!("source"));
        app.workspace
            .sessions
            .insert(source, cshell_domain::SessionId::new());
        app.switch_tab_view(source);
        let clone = app
            .workspace
            .clone_session_tab(source)
            .unwrap_or_else(|| panic!("clone"));
        app.switch_tab_view(clone);
        app.workspace.pending_launch = Some(clone);
        app.view_model.selected_tab = Some(source);
        app.activate_workspace_tab(source);
        assert_eq!(app.current_workspace_tab, Some(clone));
        assert_eq!(app.workspace.active(), Some(clone));
        assert_eq!(app.view_model.selected_tab, Some(clone));
        app.close_workspace_tab(clone);
        assert!(
            app.workspace
                .document
                .bindings
                .iter()
                .any(|b| b.tab_id == clone)
        );
        assert_eq!(app.workspace.pending_launch, Some(clone));
    }

    #[test]
    fn hidden_tab_receives_its_pending_log_reflow_and_closed_tab_cache_is_discarded() {
        let mut app = super::DesktopApp::default();
        let first = app
            .workspace
            .add(None, "First".into())
            .unwrap_or_else(|| panic!("tab"));
        let second = app
            .workspace
            .add(None, "Second".into())
            .unwrap_or_else(|| panic!("tab"));
        app.switch_tab_view(first);
        let mut surface = cshell_render::LogSurfaceModel::default();
        surface
            .submit_page(super::visual_corpus::log_page())
            .unwrap_or_else(|e| panic!("{e}"));
        let request = surface
            .request_reflow(40)
            .unwrap_or_else(|| panic!("reflow"));
        app.log_surface = Some(surface);
        app.switch_tab_view(second);
        assert!(!app.apply_log_reflow(super::TabReflowResult {
            tab_id: Some(first),
            result: request.execute()
        }));
        app.switch_tab_view(first);
        assert!(
            app.log_surface
                .as_ref()
                .and_then(|s| s.prepare_frame(10))
                .is_some()
        );
        app.close_workspace_tab(first);
        assert!(!app.cached_tab_views.contains_key(&first));
        assert_eq!(app.current_workspace_tab, Some(second));
        app.close_workspace_tab(second);
        assert!(app.log_surface.is_none());
        assert!(app.current_workspace_tab.is_none());
    }

    #[test]
    fn visible_background_pane_reflow_requests_redraw() {
        let mut app = super::DesktopApp::default();
        let first = app
            .workspace
            .add(None, "First".into())
            .unwrap_or_else(|| panic!("tab"));
        app.switch_tab_view(first);
        let mut surface = cshell_render::LogSurfaceModel::default();
        surface
            .submit_page(super::visual_corpus::log_page())
            .unwrap_or_else(|e| panic!("{e}"));
        let request = surface
            .request_reflow(40)
            .unwrap_or_else(|| panic!("reflow"));
        app.log_surface = Some(surface);
        let second = app
            .workspace
            .split(cshell_domain::SplitAxis::Horizontal)
            .unwrap_or_else(|| panic!("split"));
        app.switch_tab_view(second);
        assert!(app.apply_log_reflow(super::TabReflowResult {
            tab_id: Some(first),
            result: request.execute(),
        }));
    }

    #[test]
    fn moved_terminal_view_keeps_snapshot_and_search_but_drops_pending_paste() {
        let mut source = super::DesktopApp::default();
        let tab = source
            .workspace
            .add(None, "Live".into())
            .unwrap_or_else(|| panic!("tab"));
        let session = cshell_domain::SessionId::new();
        source.workspace.sessions.insert(tab, session);
        source.switch_tab_view(tab);
        let snapshot = std::sync::Arc::new(super::visual_corpus::snapshot());
        source.terminal_surface.submit_snapshot(snapshot.clone());
        source.terminal_search_query = "needle".into();
        source.terminal_search_open = true;
        source.pending_paste = Some(super::PendingPaste {
            session_id: session,
            session_title: "Live".into(),
            text: "unsafe\n".into(),
            local_only: false,
            target_tab: Some(tab),
        });
        let target_id = source
            .workspace
            .new_window()
            .unwrap_or_else(|| panic!("window"));
        assert!(source.workspace.move_to_window(tab, target_id));
        let (view, connection) = source.take_tab_for_transfer(tab);
        assert!(connection.is_none());
        assert!(source.pending_paste.is_none());
        assert!(source.current_workspace_tab.is_none());
        let mut target = super::DesktopApp {
            workspace: workspace_for_window(&source.workspace, target_id),
            ..super::DesktopApp::default()
        };
        target.cached_tab_views.insert(tab, view);
        target.activate_workspace_tab(tab);
        assert_eq!(target.current_workspace_tab, Some(tab));
        assert_eq!(target.view_model.selected, Some(session));
        assert_eq!(target.terminal_search_query, "needle");
        assert!(target.terminal_search_open);
        assert!(std::sync::Arc::ptr_eq(
            target
                .terminal_surface
                .latest_snapshot()
                .unwrap_or_else(|| panic!("snapshot")),
            &snapshot
        ));
    }

    fn workspace_for_window(
        source: &super::workspace_model::DesktopWorkspace,
        id: cshell_domain::WorkspaceWindowId,
    ) -> super::workspace_model::DesktopWorkspace {
        super::workspace_model::DesktopWorkspace {
            document: source.document.clone(),
            sessions: source.sessions.clone(),
            pending_launch: None,
            writable: true,
            window_id: id,
        }
    }

    #[test]
    fn closing_terminal_search_releases_widget_focus_and_invalidates_pending_results() {
        let mut app = super::DesktopApp::default();
        app.terminal_search_open = true;
        app.terminal_search_focus_requested = true;
        app.terminal_search_error = Some("invalid expression".into());
        let id = egui::Id::new("search-focus-regression");
        app.egui_context.memory_mut(|m| m.request_focus(id));
        let revision = app.terminal_search_revision;
        app.close_terminal_search();
        assert!(!app.terminal_search_open && !app.terminal_search_focus_requested);
        assert!(app.egui_context.memory(|m| m.focused()).is_none());
        assert!(app.terminal_search_error.is_none());
        assert!(app.terminal_search_revision > revision);
    }

    #[test]
    fn tab_switch_preserves_search_state_and_cancels_stale_paste() {
        let mut app = super::DesktopApp::default();
        let first = app
            .workspace
            .add(None, "First".into())
            .unwrap_or_else(|| panic!("tab"));
        let second = app
            .workspace
            .add(None, "Second".into())
            .unwrap_or_else(|| panic!("tab"));
        app.switch_tab_view(first);
        app.terminal_search_query = "first query".into();
        app.terminal_search_open = true;
        app.terminal_search_options.case_sensitive = true;
        app.pending_paste = Some(super::PendingPaste {
            session_id: cshell_domain::SessionId::new(),
            session_title: "First".into(),
            text: "danger\n".into(),
            local_only: false,
            target_tab: Some(first),
        });
        let revision = app.terminal_search_revision;
        app.switch_tab_view(second);
        assert!(app.terminal_search_query.is_empty());
        assert!(!app.terminal_search_open);
        assert!(app.pending_paste.is_none());
        assert!(app.terminal_search_revision > revision);
        app.terminal_search_query = "second query".into();
        app.switch_tab_view(first);
        assert_eq!(app.terminal_search_query, "first query");
        assert!(app.terminal_search_open);
        assert!(app.terminal_search_options.case_sensitive);
        assert!(app.pending_paste.is_none());
        app.switch_tab_view(second);
        assert_eq!(app.terminal_search_query, "second query");
    }

    #[test]
    fn paste_shortcuts_require_a_single_pressed_command_chord() {
        let v = Key::Character("v".into());
        let insert = Key::Named(NamedKey::Insert);
        for modifiers in [
            ModifiersState::SUPER,
            ModifiersState::CONTROL | ModifiersState::SHIFT,
        ] {
            assert!(matches_terminal_paste_shortcut(
                ElementState::Pressed,
                false,
                &v,
                modifiers
            ));
            assert!(!matches_terminal_paste_shortcut(
                ElementState::Released,
                false,
                &v,
                modifiers
            ));
            assert!(!matches_terminal_paste_shortcut(
                ElementState::Pressed,
                true,
                &v,
                modifiers
            ));
        }
        assert!(matches_terminal_paste_shortcut(
            ElementState::Pressed,
            false,
            &insert,
            ModifiersState::SHIFT
        ));
        assert!(!matches_terminal_paste_shortcut(
            ElementState::Pressed,
            false,
            &v,
            ModifiersState::CONTROL
        ));
        assert!(!matches_terminal_paste_shortcut(
            ElementState::Pressed,
            false,
            &v,
            ModifiersState::SUPER | ModifiersState::ALT
        ));
    }

    #[test]
    fn paste_decision_bounds_input_and_requires_explicit_confirmation_for_controls() {
        assert_eq!(
            decide_terminal_paste(Some("中文🙂".to_owned())),
            Ok(PasteDecision::Immediate("中文🙂".to_owned()))
        );
        for text in [
            "echo one\necho two",
            "echo one\r",
            "echo\tword",
            "x\u{1b}[31m",
        ] {
            assert_eq!(
                decide_terminal_paste(Some(text.to_owned())),
                Ok(PasteDecision::Confirm(text.to_owned()))
            );
        }
        assert!(decide_terminal_paste(None).is_err());
        assert!(decide_terminal_paste(Some(String::new())).is_err());
        assert!(
            decide_terminal_paste(Some("x".repeat(cshell_ipc::MAX_TERMINAL_INPUT_BYTES + 1)))
                .is_err()
        );
        assert_eq!(paste_preview("中\n\t\u{1b}"), "中\\n\n\\t\\u{1b}");
        assert!(paste_preview(&"🙂".repeat(401)).contains("仅预览前 400 个字符"));
    }

    #[test]
    fn paste_decision_requires_confirmation_for_destructive_invisible_and_long_single_lines() {
        for risky in [
            "reboot",
            "rm -rf /tmp/cshell-test",
            "shutdown -h now",
            "echo \u{202e}foo",
            "hello\u{200b}world",
            "\u{feff}ls -la",
        ] {
            assert_eq!(
                decide_terminal_paste(Some(risky.to_owned())),
                Ok(PasteDecision::Confirm(risky.to_owned())),
                "risky single-line paste must require confirmation: {risky:?}"
            );
        }
        let over_preview_limit = "a".repeat(4097);
        assert_eq!(
            decide_terminal_paste(Some(over_preview_limit.clone())),
            Ok(PasteDecision::Confirm(over_preview_limit))
        );
        let at_preview_limit = "a".repeat(4096);
        assert_eq!(
            decide_terminal_paste(Some(at_preview_limit.clone())),
            Ok(PasteDecision::Immediate(at_preview_limit))
        );
        assert_eq!(
            decide_terminal_paste(Some("echo hello".to_owned())),
            Ok(PasteDecision::Immediate("echo hello".to_owned()))
        );
    }

    #[test]
    fn scrollbar_maps_track_positions_to_stable_line_ids_and_tail_mode() {
        assert_eq!(
            log_scrollbar_action(0.0, 1_000),
            LogScrollbarAction::JumpTo(1)
        );
        assert_eq!(
            log_scrollbar_action(0.5, 1_000),
            LogScrollbarAction::JumpTo(501)
        );
        assert_eq!(
            log_scrollbar_action(1.0, 1_000),
            LogScrollbarAction::FollowTail
        );
    }

    #[test]
    fn terminal_pointer_mapping_is_bounded_and_rejects_viewport_edges() {
        let viewport = TerminalViewport {
            x: 10,
            y: 20,
            width: 800,
            height: 400,
        };
        assert_eq!(
            terminal_point_at(PhysicalPosition::new(10.0, 20.0), viewport, 20, 80),
            Some(TerminalCellPoint { row: 0, column: 0 })
        );
        assert_eq!(
            terminal_point_at(PhysicalPosition::new(809.9, 419.9), viewport, 20, 80),
            Some(TerminalCellPoint {
                row: 19,
                column: 79,
            })
        );
        assert_eq!(
            terminal_point_at(PhysicalPosition::new(810.0, 100.0), viewport, 20, 80),
            None
        );
        assert_eq!(
            terminal_point_at(PhysicalPosition::new(100.0, 420.0), viewport, 20, 80),
            None
        );
        assert_eq!(
            terminal_point_at(PhysicalPosition::new(100.0, 100.0), viewport, 0, 80),
            None
        );
    }

    #[test]
    fn search_query_byte_limit_never_splits_utf8() {
        let mut query = "ab界cd".to_owned();
        truncate_utf8_bytes(&mut query, 4);
        assert_eq!(query, "ab");
        truncate_utf8_bytes(&mut query, 1);
        assert_eq!(query, "a");
    }

    #[test]
    fn triple_click_requires_the_same_cell_and_a_bounded_interval() {
        let mut state = TerminalClickState::default();
        let started = Instant::now();
        let point = TerminalCellPoint { row: 2, column: 3 };
        assert_eq!(register_terminal_click(&mut state, point, started), 1);
        assert_eq!(
            register_terminal_click(&mut state, point, started + Duration::from_millis(100)),
            2
        );
        assert_eq!(
            register_terminal_click(&mut state, point, started + Duration::from_millis(200)),
            3
        );
        assert_eq!(
            register_terminal_click(&mut state, point, started + Duration::from_millis(300)),
            1
        );
        assert_eq!(
            register_terminal_click(
                &mut state,
                TerminalCellPoint { row: 2, column: 4 },
                started + Duration::from_millis(350),
            ),
            1
        );
        assert_eq!(
            register_terminal_click(
                &mut state,
                TerminalCellPoint { row: 2, column: 4 },
                started + TERMINAL_MULTI_CLICK_INTERVAL + Duration::from_millis(400),
            ),
            1
        );
    }

    #[test]
    fn failed_local_shell_launch_does_not_poison_preferred_shell_and_older_daemon_degrades_to_default()
     {
        let mut app = super::DesktopApp::default();
        app.workspace_loaded = true;
        app.view_model.local_shells = vec![
            cshell_ui::LocalShellOptionViewModel {
                name: "PowerShell 7".into(),
                program: "C:\\Program Files\\PowerShell\\7\\pwsh.exe".into(),
            },
            cshell_ui::LocalShellOptionViewModel {
                name: "Command Prompt".into(),
                program: "C:\\Windows\\System32\\cmd.exe".into(),
            },
        ];

        // Queueing a discovered shell launch against a not-yet-negotiated daemon must NOT
        // mutate preferred_local_shell before the daemon confirms launch success.
        let tab = app
            .workspace
            .add_local_shell(
                Some(app.view_model.local_shells[1].program.clone()),
                "Command Prompt".into(),
            )
            .unwrap_or_else(|| panic!("tab"));
        app.switch_tab_view(tab);
        app.workspace.pending_launch = Some(tab);
        app.pending_preferred_local_shell =
            Some((tab, app.view_model.local_shells[1].program.clone()));
        assert_eq!(app.view_model.preferred_local_shell, None);

        // Older minor-83 daemon rejects NewLocalShell during handshake/launch.
        let older_view = super::daemon_connection::DesktopDaemonView {
            protocol_negotiated: true,
            discovered_local_shell_supported: false,
            connected: false,
            session_opening: false,
            launch_error: Some(
                "当前后台服务版本不支持直接选择终端类型，请重启后台服务后重试".into(),
            ),
            ..Default::default()
        };
        assert!(app.sync_daemon_local_shell_capability(&older_view));
        assert!(app.clear_failed_pending_launch(&older_view));
        assert_eq!(app.view_model.discovered_local_shell_supported, Some(false));
        assert_eq!(app.view_model.preferred_local_shell, None);
        assert_eq!(app.pending_preferred_local_shell, None);
        assert!(app.workspace.pending_launch.is_none());
        assert!(
            app.view_model
                .input_warning
                .as_deref()
                .is_some_and(|msg| msg.contains("不支持直接选择终端类型"))
        );

        // Attempting direct selection while on minor-83 daemon does not add a tab or touch preference.
        let tabs_before = app.workspace.document.bindings.len();
        assert!(app.open_local_shell_index(1));
        assert_eq!(app.workspace.document.bindings.len(), tabs_before);
        assert_eq!(app.view_model.preferred_local_shell, None);

        // Even if a prior session persisted preferred_local_shell, '+' degrades to default shell.
        app.view_model.preferred_local_shell = Some(app.view_model.local_shells[1].program.clone());
        app.new_workspace_tab();
        let newest = app
            .workspace
            .document
            .bindings
            .last()
            .unwrap_or_else(|| panic!("newest tab"));
        assert_eq!(newest.local_program, None);
        assert_eq!(newest.title, "本地终端");

        // Once connected to a minor-84 daemon, preference commits ONLY after session binds.
        let newer_view = super::daemon_connection::DesktopDaemonView {
            protocol_negotiated: true,
            discovered_local_shell_supported: true,
            ..Default::default()
        };
        assert!(app.sync_daemon_local_shell_capability(&newer_view));
        app.view_model.preferred_local_shell = None;
        let promoted_tab = app
            .workspace
            .add_local_shell(
                Some(app.view_model.local_shells[1].program.clone()),
                "Command Prompt".into(),
            )
            .unwrap_or_else(|| panic!("promoted tab"));
        app.workspace.pending_launch = Some(promoted_tab);
        app.pending_preferred_local_shell =
            Some((promoted_tab, app.view_model.local_shells[1].program.clone()));
        assert_eq!(app.view_model.preferred_local_shell, None);
        let bound = app
            .workspace
            .observe(
                cshell_domain::SessionId::new(),
                None,
                "Command Prompt".into(),
            )
            .unwrap_or_else(|| panic!("observed tab"));
        assert_eq!(bound, promoted_tab);
        assert!(app.commit_pending_preferred_local_shell(bound, None));
        assert_eq!(
            app.view_model.preferred_local_shell.as_deref(),
            Some("C:\\Windows\\System32\\cmd.exe")
        );
        assert_eq!(app.pending_preferred_local_shell, None);
    }

    #[test]
    fn batch_tab_close_prompts_for_active_sessions_closes_disconnected_directly_and_targets_split_group()
     {
        let mut app = super::DesktopApp::default();
        app.workspace_loaded = true;
        app.workspace.writable = true;

        // Build 3 tabs in group 1: t0 (running), t1 (running), t2 (disconnected placeholder),
        // plus t3 (disconnected SSH) in group 1.
        let group1 = app.workspace.focused_group();
        let t0 = app
            .workspace
            .add(None, "Running-0".into())
            .unwrap_or_else(|| panic!("t0"));
        let t1 = app
            .workspace
            .add(None, "Running-1".into())
            .unwrap_or_else(|| panic!("t1"));
        let t2 = app
            .workspace
            .add(None, "Placeholder-2".into())
            .unwrap_or_else(|| panic!("t2"));
        let t3 = app
            .workspace
            .add(None, "Disconnected-SSH".into())
            .unwrap_or_else(|| panic!("t3"));
        app.workspace
            .sessions
            .insert(t0, cshell_domain::SessionId::new());
        app.workspace
            .sessions
            .insert(t1, cshell_domain::SessionId::new());
        app.view_model
            .ssh_tab_states
            .insert(t3, cshell_ui::SshConnectionState::Disconnected);
        app.view_model.disconnected_tabs.insert(t2);
        app.view_model.disconnected_tabs.insert(t3);

        // Split horizontally into group 2 so we verify group scoping and group-targeted creation.
        let split_tab = app
            .workspace
            .split(cshell_domain::SplitAxis::Horizontal)
            .unwrap_or_else(|| panic!("split"));
        let group2 = app
            .workspace
            .group_of_tab(split_tab)
            .unwrap_or_else(|| panic!("group2"));
        assert_ne!(group1, group2);
        app.workspace
            .sessions
            .insert(split_tab, cshell_domain::SessionId::new());

        // 1) Resolve scopes strictly within group1 (never leaking into group2).
        let (left_of_t2, keep) =
            app.resolve_tab_close_targets(cshell_ui::TabCloseScope::LeftOf(t2));
        assert_eq!(left_of_t2, vec![t0, t1]);
        assert_eq!(keep, Some(t2));
        let (right_of_t1, keep) =
            app.resolve_tab_close_targets(cshell_ui::TabCloseScope::RightOf(t1));
        assert_eq!(right_of_t1, vec![t2, t3]);
        assert_eq!(keep, Some(t1));
        let (other_t1, keep) = app.resolve_tab_close_targets(cshell_ui::TabCloseScope::Other(t1));
        assert_eq!(other_t1, vec![t0, t2, t3]);
        assert_eq!(keep, Some(t1));
        let (disconnected, _) =
            app.resolve_tab_close_targets(cshell_ui::TabCloseScope::Disconnected(Some(group1)));
        assert_eq!(disconnected, vec![t2, t3]);

        // 2) Closing "Other(t1)" includes running t0 -> must open confirm_batch_close modal.
        app.request_close_workspace_tabs(cshell_ui::TabCloseScope::Other(t1), false);
        let confirm = app
            .view_model
            .confirm_batch_close
            .as_ref()
            .unwrap_or_else(|| panic!("expected batch close confirmation"));
        assert_eq!(confirm.total_tabs, 3);
        assert_eq!(confirm.active_sessions, 1);
        assert!(confirm.focus_requested);
        assert!(app.view_model.confirm_open());

        // Clear confirmation and verify closing ONLY disconnected tabs executes immediately without prompting.
        app.view_model.confirm_batch_close = None;
        app.request_close_workspace_tabs(
            cshell_ui::TabCloseScope::Disconnected(Some(group1)),
            false,
        );
        assert!(app.view_model.confirm_batch_close.is_none());
        assert_eq!(app.workspace.tabs_in_group(Some(group1)), vec![t0, t1]);
        assert_eq!(app.workspace.tabs_in_group(Some(group2)), vec![split_tab]);

        // 3) Double-clicking blank area in group1 creates the new local shell tab inside group1
        //    even though group2 was currently focused.
        assert_eq!(app.workspace.focused_group(), group2);
        app.new_workspace_tab_in_group(group1);
        assert_eq!(app.workspace.focused_group(), group1);
        assert_eq!(app.workspace.tabs_in_group(Some(group1)).len(), 3);
        assert_eq!(app.workspace.tabs_in_group(Some(group2)), vec![split_tab]);

        // 4) Closing RightOf(t1) where only placeholder new tab exists requires no confirmation.
        app.request_close_workspace_tabs(cshell_ui::TabCloseScope::RightOf(t1), false);
        assert!(app.view_model.confirm_batch_close.is_none());
        assert_eq!(app.workspace.tabs_in_group(Some(group1)), vec![t0, t1]);
    }

    #[test]
    fn batch_close_confirm_freezes_snapshot_and_refreshes_on_drift() {
        use std::sync::{Arc, Mutex};

        let mut app = crate::DesktopApp::default();
        app.workspace_loaded = true;
        app.workspace.writable = true;

        let t1 = app.workspace.add(None, "Running 1".into()).unwrap();
        let t2 = app.workspace.add(None, "Disconnected".into()).unwrap();
        let group1 = app.workspace.group_of_tab(t1).unwrap();
        let s1 = cshell_domain::SessionId::new();
        app.workspace.sessions.insert(t1, s1);
        app.view_model.disconnected_tabs.insert(t2);

        let shared = Arc::new(Mutex::new(crate::daemon_connection::DesktopDaemonView {
            connected: true,
            session_id: Some(s1),
            session_running: true,
            ..Default::default()
        }));
        let (conn, _rx) = crate::daemon_connection::DesktopDaemonConnection::for_shared_view_test(
            Arc::clone(&shared),
        );
        app.daemon = Some(conn);
        app.current_workspace_tab = Some(t1);

        let scope = cshell_ui::TabCloseScope::All(Some(group1));
        app.request_close_workspace_tabs(scope, false);
        let confirm = app.view_model.confirm_batch_close.as_ref().unwrap();
        assert_eq!(confirm.total_tabs, 2);
        assert_eq!(confirm.active_sessions, 1);
        assert!(confirm.refreshed_notice.is_none());

        // Drift 1: a new running tab arrives in the group before confirmation.
        let t3 = app.workspace.add(None, "Transferred".into()).unwrap();
        let s3 = cshell_domain::SessionId::new();
        app.workspace.sessions.insert(t3, s3);

        app.request_close_workspace_tabs(scope, true);
        assert!(
            app.closing_workspace_tab.is_none(),
            "stale confirmation must not terminate newly added running session"
        );
        assert!(app.pending_close_tabs.is_empty());
        assert_eq!(app.workspace.tabs_in_group(Some(group1)), vec![t1, t2, t3]);
        let refreshed = app.view_model.confirm_batch_close.as_ref().unwrap();
        assert_eq!(refreshed.total_tabs, 3);
        assert_eq!(refreshed.active_sessions, 2);
        assert!(refreshed.refreshed_notice.is_some());

        // Drift 2: the previously disconnected tab reconnects in place before confirmation.
        let s2 = cshell_domain::SessionId::new();
        app.workspace.sessions.insert(t2, s2);
        app.view_model.disconnected_tabs.remove(&t2);

        app.request_close_workspace_tabs(scope, true);
        assert!(app.closing_workspace_tab.is_none());
        let refreshed_again = app.view_model.confirm_batch_close.as_ref().unwrap();
        assert_eq!(refreshed_again.total_tabs, 3);
        assert_eq!(refreshed_again.active_sessions, 3);
        assert!(refreshed_again.refreshed_notice.is_some());

        // Now confirm without further drift: batch close begins on the exact snapshot.
        app.request_close_workspace_tabs(scope, true);
        assert!(app.view_model.confirm_batch_close.is_none());
        assert_eq!(
            app.closing_workspace_tab.map(|pending| pending.tab),
            Some(t1)
        );
        assert_eq!(
            app.pending_close_tabs.iter().copied().collect::<Vec<_>>(),
            vec![t2, t3]
        );
    }

    #[test]
    fn batch_close_completes_and_recovers_from_error_after_tab_switch() {
        use std::sync::{Arc, Mutex};

        let make_app = || {
            let mut app = crate::DesktopApp::default();
            app.workspace_loaded = true;
            app.workspace.writable = true;

            let t1 = app.workspace.add(None, "Close 1".into()).unwrap();
            let t2 = app.workspace.add(None, "Close 2".into()).unwrap();
            let t_keep = app.workspace.add(None, "Keep".into()).unwrap();
            let s1 = cshell_domain::SessionId::new();
            let s2 = cshell_domain::SessionId::new();
            let s_keep = cshell_domain::SessionId::new();
            app.workspace.sessions.insert(t1, s1);
            app.workspace.sessions.insert(t2, s2);
            app.workspace.sessions.insert(t_keep, s_keep);
            app.workspace.select(t1);

            let v1 = Arc::new(Mutex::new(crate::daemon_connection::DesktopDaemonView {
                connected: true,
                session_id: Some(s1),
                ..Default::default()
            }));
            let v2 = Arc::new(Mutex::new(crate::daemon_connection::DesktopDaemonView {
                connected: true,
                session_id: Some(s2),
                ..Default::default()
            }));
            let v_keep = Arc::new(Mutex::new(crate::daemon_connection::DesktopDaemonView {
                connected: true,
                session_id: Some(s_keep),
                ..Default::default()
            }));
            let (c1, rx1) = crate::daemon_connection::DesktopDaemonConnection::for_shared_view_test(
                Arc::clone(&v1),
            );
            let (c2, rx2) = crate::daemon_connection::DesktopDaemonConnection::for_shared_view_test(
                Arc::clone(&v2),
            );
            let (c_keep, rx_keep) =
                crate::daemon_connection::DesktopDaemonConnection::for_shared_view_test(
                    Arc::clone(&v_keep),
                );
            app.daemon = Some(c1);
            app.current_workspace_tab = Some(t1);
            app.pane_daemons.insert(t2, c2);
            app.pane_daemons.insert(t_keep, c_keep);
            {
                let mut opened = app.opened_sessions.lock().unwrap();
                opened.extend([s1, s2, s_keep]);
            }
            app.view_model.sessions = vec![
                cshell_ui::SessionTabViewModel {
                    id: s1,
                    title: "Close 1".into(),
                    connected: true,
                },
                cshell_ui::SessionTabViewModel {
                    id: s2,
                    title: "Close 2".into(),
                    connected: false,
                },
                cshell_ui::SessionTabViewModel {
                    id: s_keep,
                    title: "Keep".into(),
                    connected: false,
                },
            ];
            (
                app,
                (t1, t2, t_keep),
                (s1, s2, s_keep),
                (v1, v2, v_keep),
                (rx1, rx2, rx_keep),
            )
        };

        // Case A: switching away while t1 is closing still consumes t1's receipt and finishes t2.
        let (mut app, (t1, t2, t_keep), (s1, s2, s_keep), (v1, v2, _v_keep), (_rx1, _rx2, _rxk)) =
            make_app();
        app.start_closing_workspace_tabs(vec![t1, t2]);
        assert_eq!(app.closing_workspace_tab.map(|p| p.tab), Some(t1));

        // User switches foreground view to t_keep while t1's CloseView is still in flight.
        app.switch_tab_view(t_keep);
        assert_eq!(app.current_workspace_tab, Some(t_keep));
        assert!(app.pane_daemons.contains_key(&t1));

        // Deliver t1 close completion on the background connection now inside pane_daemons.
        {
            let mut view = v1.lock().unwrap();
            view.session_id = None;
            view.close_pending = None;
            view.closed_session = Some(s1);
        }
        assert!(app.sync_workspace());
        assert!(!app.workspace.sessions.contains_key(&t1));
        assert!(
            !app.opened_sessions.lock().unwrap().contains(&s1),
            "background close must remove closed session from opened_sessions"
        );
        assert!(
            !app.view_model.sessions.iter().any(|entry| entry.id == s1),
            "background close must remove closed session from session management list"
        );
        assert_eq!(
            app.closing_workspace_tab.map(|p| p.tab),
            Some(t2),
            "batch close queue should advance to t2 after t1 closes in background"
        );
        assert!(app.pending_close_tabs.is_empty());

        // Deliver t2 close completion on t2's background connection.
        {
            let mut view = v2.lock().unwrap();
            view.session_id = None;
            view.close_pending = None;
            view.closed_session = Some(s2);
        }
        assert!(app.sync_workspace());
        assert!(app.closing_workspace_tab.is_none());
        assert!(app.pending_close_tabs.is_empty());
        assert_eq!(app.workspace.tabs_in_group(None), vec![t_keep]);
        assert_eq!(app.current_workspace_tab, Some(t_keep));
        assert_eq!(
            app.opened_sessions
                .lock()
                .unwrap()
                .iter()
                .copied()
                .collect::<Vec<_>>(),
            vec![s_keep]
        );
        assert_eq!(
            app.view_model
                .sessions
                .iter()
                .map(|entry| entry.id)
                .collect::<Vec<_>>(),
            vec![s_keep]
        );

        // Case B: switching away while t1 is closing and receiving close_error clears busy state.
        let (mut app, (t1, t2, t_keep), _sessions, (v1, _v2, _v_keep), (_rx1, _rx2, _rxk)) =
            make_app();
        app.start_closing_workspace_tabs(vec![t1, t2]);
        assert_eq!(app.closing_workspace_tab.map(|p| p.tab), Some(t1));
        app.switch_tab_view(t_keep);
        {
            let mut view = v1.lock().unwrap();
            view.close_pending = None;
            view.close_error = Some("terminate failed".into());
        }
        assert!(app.sync_workspace());
        assert!(app.closing_workspace_tab.is_none());
        assert!(app.pending_close_tabs.is_empty());
        assert_eq!(
            app.view_model.input_warning.as_deref(),
            Some("terminate failed")
        );
        assert_eq!(app.workspace.tabs_in_group(None), vec![t1, t2, t_keep]);
    }

    #[test]
    fn open_local_shell_in_group_and_saved_profile_target_unfocused_split() {
        use std::sync::{Arc, Mutex};

        let mut app = crate::DesktopApp::default();
        app.workspace_loaded = true;
        app.workspace.writable = true;

        let t1 = app.workspace.add(None, "Left".into()).unwrap();
        let group1 = app.workspace.group_of_tab(t1).unwrap();
        let t2 = app
            .workspace
            .split(cshell_domain::SplitAxis::Horizontal)
            .unwrap();
        let group2 = app.workspace.group_of_tab(t2).unwrap();
        assert_ne!(group1, group2);
        // Right pane (group2) is currently focused.
        assert_eq!(app.workspace.focused_group(), group2);

        app.view_model.discovered_local_shell_supported = Some(true);
        app.view_model.local_shells = vec![
            cshell_ui::LocalShellOptionViewModel {
                name: "PowerShell 7".into(),
                program: "pwsh.exe".into(),
            },
            cshell_ui::LocalShellOptionViewModel {
                name: "Git Bash".into(),
                program: "bash.exe".into(),
            },
        ];
        let shared = Arc::new(Mutex::new(crate::daemon_connection::DesktopDaemonView {
            connected: true,
            ..Default::default()
        }));
        let (conn, open_rx) =
            crate::daemon_connection::DesktopDaemonConnection::for_shared_view_test(Arc::clone(
                &shared,
            ));
        app.daemon = Some(conn);

        // Out-of-bounds local shell index must not steal group focus.
        assert!(!app.open_local_shell_in_group(99, group1));
        assert_eq!(app.workspace.focused_group(), group2);

        // Selecting Git Bash from unfocused group1's picker creates the tab inside group1.
        assert!(app.open_local_shell_in_group(1, group1));
        assert_eq!(app.workspace.focused_group(), group1);
        assert_eq!(app.workspace.tabs_in_group(Some(group1)).len(), 2);
        assert_eq!(app.workspace.tabs_in_group(Some(group2)), vec![t2]);
        assert!(matches!(
            open_rx.borrow().as_ref(),
            Some(crate::daemon_connection::DesktopSessionAction::NewLocalShell(program))
                if program == "bash.exe"
        ));

        // While a launch is already pending, new_workspace_tab_in_group must not shift focus.
        app.new_workspace_tab_in_group(group2);
        assert_eq!(app.workspace.focused_group(), group1);

        // Saved profile launch in group2 must not reuse a failed profile tab sitting in group1.
        app.workspace.pending_launch = None;
        let profile_id = cshell_domain::ProfileId::new();
        let failed_tab = app
            .workspace
            .add(Some(profile_id), "Saved Local".into())
            .unwrap();
        assert_eq!(app.workspace.group_of_tab(failed_tab), Some(group1));
        let (conn_failed, _rx_failed) =
            crate::daemon_connection::DesktopDaemonConnection::for_shared_view_test(Arc::clone(
                &shared,
            ));
        app.daemon = Some(conn_failed);
        app.current_workspace_tab = Some(failed_tab);
        {
            let mut view = shared.lock().unwrap();
            view.session_profile_id = Some(profile_id);
            view.launch_error = Some("previous failure".into());
        }
        assert!(app.workspace.focus_group(group2));
        assert!(app.prepare_profile_tab(profile_id));
        let created = app.workspace.pending_launch.unwrap();
        assert_ne!(created, failed_tab);
        assert_eq!(app.workspace.group_of_tab(created), Some(group2));
    }

    #[test]
    fn local_terminal_drop_inserts_escaped_paths_focuses_unfocused_split_and_guards_risky_and_ssh()
    {
        use std::{
            path::PathBuf,
            sync::{Arc, Mutex},
        };

        let mut app = crate::DesktopApp::default();
        app.workspace_loaded = true;
        app.workspace.writable = true;

        let t_ps = app
            .workspace
            .add_local_shell(
                Some(r"C:\Program Files\PowerShell\7\pwsh.exe".into()),
                "PowerShell 7".into(),
            )
            .unwrap();
        let group1 = app.workspace.group_of_tab(t_ps).unwrap();
        let t_disc = app
            .workspace
            .add_local_shell(None, "Exited Local".into())
            .unwrap();
        let t_ssh = app.workspace.add(None, "Prod SSH".into()).unwrap();
        let t_wsl = app
            .workspace
            .split(cshell_domain::SplitAxis::Horizontal)
            .unwrap();
        let group2 = app.workspace.group_of_tab(t_wsl).unwrap();
        assert_ne!(group1, group2);
        app.workspace
            .document
            .bindings
            .iter_mut()
            .find(|b| b.tab_id == t_wsl)
            .unwrap()
            .local_program = Some(r"C:\Windows\System32\wsl.exe".into());

        let s_ps = cshell_domain::SessionId::new();
        let s_wsl = cshell_domain::SessionId::new();
        let s_ssh = cshell_domain::SessionId::new();
        app.workspace.sessions.insert(t_ps, s_ps);
        app.workspace.sessions.insert(t_wsl, s_wsl);
        app.workspace.sessions.insert(t_ssh, s_ssh);
        app.view_model.disconnected_tabs.insert(t_disc);
        app.view_model
            .ssh_tab_states
            .insert(t_ssh, cshell_ui::SshConnectionState::Connected);

        let v_ps = Arc::new(Mutex::new(crate::daemon_connection::DesktopDaemonView {
            connected: true,
            session_id: Some(s_ps),
            session_running: true,
            input_security: crate::daemon_input::DesktopInputSecurity::Terminal,
            ..Default::default()
        }));
        let v_wsl = Arc::new(Mutex::new(crate::daemon_connection::DesktopDaemonView {
            connected: true,
            session_id: Some(s_wsl),
            session_running: true,
            input_security: crate::daemon_input::DesktopInputSecurity::Terminal,
            ..Default::default()
        }));
        let (conn_ps, mut rx_ps) =
            crate::daemon_connection::DesktopDaemonConnection::for_input_test(Arc::clone(&v_ps));
        let (conn_wsl, mut rx_wsl) =
            crate::daemon_connection::DesktopDaemonConnection::for_input_test(Arc::clone(&v_wsl));

        app.workspace.select(t_ps);
        app.current_workspace_tab = Some(t_ps);
        app.view_model.selected = Some(s_ps);
        app.daemon = Some(conn_ps);
        app.pane_daemons.insert(t_wsl, conn_wsl);
        app.view_model.pane_views = vec![
            cshell_ui::WorkspacePaneView {
                group_id: group1,
                tab_id: Some(t_ps),
                rect: egui::Rect::from_min_max(egui::pos2(0.0, 60.0), egui::pos2(500.0, 600.0)),
            },
            cshell_ui::WorkspacePaneView {
                group_id: group2,
                tab_id: Some(t_wsl),
                rect: egui::Rect::from_min_max(egui::pos2(504.0, 60.0), egui::pos2(1000.0, 600.0)),
            },
        ];

        assert!(!app.is_ssh_workspace_tab(t_ps));
        assert!(!app.is_ssh_workspace_tab(t_wsl));
        assert!(!app.is_ssh_workspace_tab(t_disc));
        assert!(app.is_ssh_workspace_tab(t_ssh));
        assert_eq!(
            app.local_shell_dialect_for_tab(Some(t_ps)),
            crate::local_drop::LocalShellDialect::PowerShell
        );
        assert_eq!(
            app.local_shell_dialect_for_tab(Some(t_wsl)),
            crate::local_drop::LocalShellDialect::Wsl
        );

        // 1) Dropping files & folder onto focused PowerShell inserts quoted paths + trailing space.
        let ps_dialect = app.local_shell_dialect_for_tab(Some(t_ps));
        assert!(app.handle_local_terminal_drop(
            Some(t_ps),
            ps_dialect,
            None,
            &[
                PathBuf::from(r"C:\My Docs\a'b.txt"),
                PathBuf::from(r"C:\Projects\app"),
            ],
            false,
            1.0,
        ));
        let ps_input = rx_ps
            .try_recv()
            .expect("PowerShell terminal should receive path paste");
        assert_eq!(
            ps_input.action,
            cshell_domain::InputAction::Paste {
                text: r"'C:\My Docs\a''b.txt' C:\Projects\app ".to_owned(),
                bracketed: true,
            }
        );
        assert!(rx_wsl.try_recv().is_err());

        // 2) Dropping onto unfocused WSL split auto-focuses group2 and inserts converted POSIX path.
        let wsl_dialect = app.local_shell_dialect_for_tab(Some(t_wsl));
        assert!(app.handle_local_terminal_drop(
            Some(t_wsl),
            wsl_dialect,
            None,
            &[PathBuf::from(r"C:\My Docs\note.md")],
            false,
            1.0,
        ));
        assert_eq!(app.current_workspace_tab, Some(t_wsl));
        assert_eq!(app.workspace.focused_group(), group2);
        let wsl_input = rx_wsl
            .try_recv()
            .expect("WSL split pane should receive converted path paste");
        assert_eq!(
            wsl_input.action,
            cshell_domain::InputAction::Paste {
                text: r"/mnt/c/My\ Docs/note.md ".to_owned(),
                bracketed: true,
            }
        );
        assert!(rx_ps.try_recv().is_err());

        // 3) Risky filename with newline routes to PasteReview with local_only = true instead of sending immediately.
        assert!(app.handle_local_terminal_drop(
            Some(t_wsl),
            wsl_dialect,
            None,
            &[PathBuf::from("/tmp/evil\nrm -rf /")],
            false,
            1.0,
        ));
        assert!(rx_wsl.try_recv().is_err());
        let review = app
            .pending_paste
            .as_ref()
            .expect("risky path should open PasteReview");
        assert!(review.local_only);
        assert_eq!(review.target_tab, Some(t_wsl));
        assert_eq!(review.session_id, s_wsl);
        assert_eq!(review.text, "'/tmp/evil\nrm -rf /' ");
        app.pending_paste = None;

        // 4) Modal-blocked drop, disconnected local tab, and SSH tab are all rejected cleanly.
        assert!(!app.handle_local_terminal_drop(
            Some(t_wsl),
            wsl_dialect,
            None,
            &[PathBuf::from(r"C:\ok.txt")],
            true,
            1.0,
        ));
        assert!(rx_wsl.try_recv().is_err());
        assert!(app.view_model.input_warning.is_some());

        app.view_model.input_warning = None;
        assert!(!app.handle_local_terminal_drop(
            Some(t_disc),
            crate::local_drop::LocalShellDialect::PowerShell,
            None,
            &[PathBuf::from(r"C:\ok.txt")],
            false,
            1.0,
        ));
        assert_eq!(app.current_workspace_tab, Some(t_wsl));
        assert!(app.view_model.input_warning.is_some());

        assert!(!app.handle_local_terminal_drop(
            Some(t_ssh),
            crate::local_drop::LocalShellDialect::Posix,
            None,
            &[PathBuf::from("/tmp/ok.txt")],
            false,
            1.0,
        ));
    }

    #[test]
    fn paused_or_busy_layout_refuses_unfocused_local_drop_without_leaking_to_foreground_ssh() {
        use std::{
            path::PathBuf,
            sync::{Arc, Mutex},
        };

        let mut app = crate::DesktopApp::default();
        app.workspace_loaded = true;
        app.workspace.writable = true;

        let t_ssh = app.workspace.add(None, "Prod SSH".into()).unwrap();
        let t_local = app
            .workspace
            .split(cshell_domain::SplitAxis::Horizontal)
            .unwrap();
        let s_ssh = cshell_domain::SessionId::new();
        let s_local = cshell_domain::SessionId::new();
        app.workspace.sessions.insert(t_ssh, s_ssh);
        app.workspace.sessions.insert(t_local, s_local);
        app.view_model
            .ssh_tab_states
            .insert(t_ssh, cshell_ui::SshConnectionState::Connected);

        let v_ssh = Arc::new(Mutex::new(crate::daemon_connection::DesktopDaemonView {
            connected: true,
            session_id: Some(s_ssh),
            session_running: true,
            input_security: crate::daemon_input::DesktopInputSecurity::Terminal,
            ..Default::default()
        }));
        let v_local = Arc::new(Mutex::new(crate::daemon_connection::DesktopDaemonView {
            connected: true,
            session_id: Some(s_local),
            session_running: true,
            input_security: crate::daemon_input::DesktopInputSecurity::Terminal,
            ..Default::default()
        }));
        let (conn_ssh, mut rx_ssh) =
            crate::daemon_connection::DesktopDaemonConnection::for_input_test(Arc::clone(&v_ssh));
        let (conn_local, mut rx_local) =
            crate::daemon_connection::DesktopDaemonConnection::for_input_test(Arc::clone(&v_local));

        app.workspace.select(t_ssh);
        app.current_workspace_tab = Some(t_ssh);
        app.view_model.selected = Some(s_ssh);
        app.daemon = Some(conn_ssh);
        app.pane_daemons.insert(t_local, conn_local);

        // Pause workspace autosave: activate_workspace_tab(t_local) returns early.
        app.workspace_connection = Some(Arc::new(
            crate::workspace_connection::WorkspaceConnection::paused_for_test(),
        ));

        // 1) Normal path dropped on right local split must NOT leak to foreground SSH session.
        assert!(!app.handle_local_terminal_drop(
            Some(t_local),
            crate::local_drop::LocalShellDialect::PowerShell,
            None,
            &[PathBuf::from(r"C:\secret\local.txt")],
            false,
            1.0,
        ));
        assert!(rx_ssh.try_recv().is_err());
        assert!(rx_local.try_recv().is_err());
        assert!(app.pending_paste.is_none());
        assert_eq!(app.current_workspace_tab, Some(t_ssh));
        assert!(app.view_model.input_warning.is_some());

        // 2) Risky path dropped on right local split while paused must NOT bind PasteReview to SSH.
        app.view_model.input_warning = None;
        assert!(!app.handle_local_terminal_drop(
            Some(t_local),
            crate::local_drop::LocalShellDialect::PowerShell,
            None,
            &[PathBuf::from("C:\\secret\\bad\npath.txt")],
            false,
            1.0,
        ));
        assert!(rx_ssh.try_recv().is_err());
        assert!(rx_local.try_recv().is_err());
        assert!(app.pending_paste.is_none());
        assert!(app.view_model.input_warning.is_some());

        // 3) Pending launch also blocks activate_workspace_tab and must refuse drop cleanly.
        app.workspace_connection = None;
        app.workspace.pending_launch = Some(cshell_domain::TabId::new());
        assert!(!app.handle_local_terminal_drop(
            Some(t_local),
            crate::local_drop::LocalShellDialect::PowerShell,
            None,
            &[PathBuf::from(r"C:\secret\local.txt")],
            false,
            1.0,
        ));
        assert!(rx_ssh.try_recv().is_err());
        assert!(rx_local.try_recv().is_err());
        assert!(app.pending_paste.is_none());
    }

    #[test]
    fn reactivating_closing_tab_after_background_receipt_consumes_receipt_and_advances_queue() {
        use std::sync::{Arc, Mutex};

        let mut app = crate::DesktopApp::default();
        app.workspace_loaded = true;
        app.workspace.writable = true;

        let t1 = app.workspace.add(None, "Close 1".into()).unwrap();
        let t2 = app.workspace.add(None, "Close 2".into()).unwrap();
        let t_keep = app.workspace.add(None, "Keep".into()).unwrap();
        let s1 = cshell_domain::SessionId::new();
        let s2 = cshell_domain::SessionId::new();
        let s_keep = cshell_domain::SessionId::new();
        app.workspace.sessions.insert(t1, s1);
        app.workspace.sessions.insert(t2, s2);
        app.workspace.sessions.insert(t_keep, s_keep);
        app.workspace.select(t1);

        let v1 = Arc::new(Mutex::new(crate::daemon_connection::DesktopDaemonView {
            connected: true,
            session_id: Some(s1),
            session_running: true,
            ..Default::default()
        }));
        let v2 = Arc::new(Mutex::new(crate::daemon_connection::DesktopDaemonView {
            connected: true,
            session_id: Some(s2),
            session_running: true,
            ..Default::default()
        }));
        let v_keep = Arc::new(Mutex::new(crate::daemon_connection::DesktopDaemonView {
            connected: true,
            session_id: Some(s_keep),
            session_running: true,
            ..Default::default()
        }));
        let (c1, rx1) = crate::daemon_connection::DesktopDaemonConnection::for_shared_view_test(
            Arc::clone(&v1),
        );
        let (c2, rx2) = crate::daemon_connection::DesktopDaemonConnection::for_shared_view_test(
            Arc::clone(&v2),
        );
        let (c_keep, _rxk) =
            crate::daemon_connection::DesktopDaemonConnection::for_shared_view_test(Arc::clone(
                &v_keep,
            ));
        app.daemon = Some(c1);
        app.current_workspace_tab = Some(t1);
        app.pane_daemons.insert(t2, c2);
        app.pane_daemons.insert(t_keep, c_keep);

        app.start_closing_workspace_tabs(vec![t1, t2]);
        assert_eq!(app.closing_workspace_tab.map(|p| p.tab), Some(t1));
        assert!(matches!(
            rx1.borrow().as_ref(),
            Some(crate::daemon_connection::DesktopSessionAction::CloseView(id, true)) if *id == s1
        ));

        // Switch away to t_keep so c1 moves into pane_daemons[t1].
        app.activate_workspace_tab(t_keep);
        assert_eq!(app.current_workspace_tab, Some(t_keep));
        assert!(app.pane_daemons.contains_key(&t1));

        // Background worker writes completion receipt on c1 BEFORE desktop polls sync_workspace.
        {
            let mut view = v1.lock().unwrap();
            view.session_id = None;
            view.close_pending = None;
            view.closed_session = Some(s1);
        }

        // User immediately clicks back to closing tab t1 before sync_workspace runs.
        app.activate_workspace_tab(t1);
        // Receipt must be consumed (not wiped by attach_session) and queue must advance to t2.
        assert!(!app.workspace.sessions.contains_key(&t1));
        assert_eq!(app.closing_workspace_tab.map(|p| p.tab), Some(t2));
        assert!(matches!(
            rx2.borrow().as_ref(),
            Some(crate::daemon_connection::DesktopSessionAction::CloseView(id, true)) if *id == s2
        ));

        // Clicking t2 while s2 is still closing must NOT overwrite CloseView with Attach.
        app.activate_workspace_tab(t2);
        assert!(matches!(
            rx2.borrow().as_ref(),
            Some(crate::daemon_connection::DesktopSessionAction::CloseView(id, true)) if *id == s2
        ));
        {
            let mut view = v2.lock().unwrap();
            view.session_id = None;
            view.close_pending = None;
            view.closed_session = Some(s2);
        }
        assert!(app.sync_workspace());
        assert!(app.closing_workspace_tab.is_none());
        assert_eq!(app.workspace.tabs_in_group(None), vec![t_keep]);
    }

    #[test]
    fn changing_preferred_local_shell_preserves_original_dialect_of_older_default_tab() {
        use std::{
            path::PathBuf,
            sync::{Arc, Mutex},
        };

        let mut app = crate::DesktopApp::default();
        app.workspace_loaded = true;
        app.workspace.writable = true;
        app.view_model.discovered_local_shell_supported = Some(true);
        app.view_model.local_shells = vec![
            cshell_ui::LocalShellOptionViewModel {
                name: "PowerShell 7".into(),
                program: r"C:\Program Files\PowerShell\7\pwsh.exe".into(),
            },
            cshell_ui::LocalShellOptionViewModel {
                name: "WSL".into(),
                program: r"C:\Windows\System32\wsl.exe".into(),
            },
        ];

        // 1) Open default tab (binding.local_program is None) while preferred_local_shell is None.
        let v_default = Arc::new(Mutex::new(crate::daemon_connection::DesktopDaemonView {
            connected: true,
            session_running: true,
            input_security: crate::daemon_input::DesktopInputSecurity::Terminal,
            ..Default::default()
        }));
        let (c_default, _rx_default_open) =
            crate::daemon_connection::DesktopDaemonConnection::for_shared_view_test(Arc::clone(
                &v_default,
            ));
        app.daemon = Some(c_default);
        app.new_workspace_tab();
        let t_default = app.workspace.pending_launch.unwrap();
        let s_default = cshell_domain::SessionId::new();
        assert_eq!(
            app.workspace
                .document
                .bindings
                .iter()
                .find(|b| b.tab_id == t_default)
                .unwrap()
                .local_program,
            None
        );
        let observed = app
            .workspace
            .observe(s_default, None, "PowerShell 7".into())
            .unwrap();
        assert_eq!(observed, t_default);
        app.record_observed_local_session_program(t_default, s_default, None, "PowerShell 7", None);

        // 2) Explicitly open WSL from dropdown, which updates global preferred_local_shell to WSL.
        let t_wsl = app
            .workspace
            .add_local_shell(Some(r"C:\Windows\System32\wsl.exe".into()), "WSL".into())
            .unwrap();
        let s_wsl = cshell_domain::SessionId::new();
        app.workspace.pending_launch = Some(t_wsl);
        app.pending_preferred_local_shell = Some((t_wsl, r"C:\Windows\System32\wsl.exe".into()));
        app.pending_launch_local_program = Some((
            t_wsl,
            crate::SessionLocalTarget {
                program: r"C:\Windows\System32\wsl.exe".into(),
                wsl_distro: None,
            },
        ));
        app.workspace.observe(s_wsl, None, "WSL".into()).unwrap();
        app.record_observed_local_session_program(t_wsl, s_wsl, None, "WSL", None);
        assert!(app.commit_pending_preferred_local_shell(t_wsl, None));
        assert_eq!(
            app.view_model.preferred_local_shell.as_deref(),
            Some(r"C:\Windows\System32\wsl.exe")
        );

        // 3) Old default tab must STILL resolve to PowerShell; new WSL tab resolves to WSL.
        assert_eq!(
            app.local_shell_dialect_and_distro_for_tab(Some(t_default)),
            (crate::local_drop::LocalShellDialect::PowerShell, None)
        );
        assert_eq!(
            app.local_shell_dialect_and_distro_for_tab(Some(t_wsl)),
            (crate::local_drop::LocalShellDialect::Wsl, None)
        );

        // 4) Drop the same Windows path into both tabs and assert each receives its own syntax.
        let v_ps = Arc::new(Mutex::new(crate::daemon_connection::DesktopDaemonView {
            connected: true,
            session_id: Some(s_default),
            session_running: true,
            input_security: crate::daemon_input::DesktopInputSecurity::Terminal,
            ..Default::default()
        }));
        let v_wsl = Arc::new(Mutex::new(crate::daemon_connection::DesktopDaemonView {
            connected: true,
            session_id: Some(s_wsl),
            session_running: true,
            input_security: crate::daemon_input::DesktopInputSecurity::Terminal,
            ..Default::default()
        }));
        let (conn_ps, mut rx_ps) =
            crate::daemon_connection::DesktopDaemonConnection::for_input_test(Arc::clone(&v_ps));
        let (conn_wsl, mut rx_wsl) =
            crate::daemon_connection::DesktopDaemonConnection::for_input_test(Arc::clone(&v_wsl));
        app.workspace.select(t_default);
        app.current_workspace_tab = Some(t_default);
        app.view_model.selected = Some(s_default);
        app.daemon = Some(conn_ps);
        app.pane_daemons.clear();
        app.pane_daemons.insert(t_wsl, conn_wsl);

        let (d_default, distro_default) =
            app.local_shell_dialect_and_distro_for_tab(Some(t_default));
        assert!(app.handle_local_terminal_drop(
            Some(t_default),
            d_default,
            distro_default.as_deref(),
            &[PathBuf::from(r"C:\Docs\note.txt")],
            false,
            1.0,
        ));
        assert_eq!(
            rx_ps.try_recv().unwrap().action,
            cshell_domain::InputAction::Paste {
                text: r"C:\Docs\note.txt ".to_owned(),
                bracketed: true,
            }
        );

        let (d_wsl, distro_wsl) = app.local_shell_dialect_and_distro_for_tab(Some(t_wsl));
        assert!(app.handle_local_terminal_drop(
            Some(t_wsl),
            d_wsl,
            distro_wsl.as_deref(),
            &[PathBuf::from(r"C:\Docs\note.txt")],
            false,
            1.0,
        ));
        assert_eq!(
            rx_wsl.try_recv().unwrap().action,
            cshell_domain::InputAction::Paste {
                text: r"/mnt/c/Docs/note.txt ".to_owned(),
                bracketed: true,
            }
        );
    }

    #[test]
    fn split_pane_pointer_blocks_routing_and_keeps_viewport_when_tab_switch_is_blocked() {
        let mut app = crate::DesktopApp::default();
        app.workspace_loaded = true;
        app.workspace.writable = true;

        let t_active = app.workspace.add(None, "Active SSH".into()).unwrap();
        let t_other = app
            .workspace
            .split(cshell_domain::SplitAxis::Horizontal)
            .unwrap();
        app.workspace.select(t_active);
        app.current_workspace_tab = Some(t_active);

        let active_rect = egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(400.0, 300.0));
        let other_rect = egui::Rect::from_min_max(egui::pos2(400.0, 0.0), egui::pos2(800.0, 300.0));
        let initial_viewport = cshell_render::TerminalViewport::from_logical_rect(active_rect, 1.0);
        app.terminal_viewport = Some(initial_viewport);
        app.view_model.pane_views = vec![
            cshell_ui::WorkspacePaneView {
                group_id: app.workspace.group_of_tab(t_active).unwrap(),
                tab_id: Some(t_active),
                rect: active_rect,
            },
            cshell_ui::WorkspacePaneView {
                group_id: app.workspace.group_of_tab(t_other).unwrap(),
                tab_id: Some(t_other),
                rect: other_rect,
            },
        ];

        // While a launch is pending, activate_workspace_tab declines switching.
        app.workspace.pending_launch = Some(t_active);
        let allowed =
            app.focus_split_pane_for_pointer(winit::dpi::PhysicalPosition::new(500.0, 100.0), 1.0);
        assert!(!allowed);
        assert_eq!(app.current_workspace_tab, Some(t_active));
        assert_eq!(app.terminal_viewport, Some(initial_viewport));

        // Once unblocked, clicking the inactive pane switches focus and updates the viewport.
        app.workspace.pending_launch = None;
        let allowed =
            app.focus_split_pane_for_pointer(winit::dpi::PhysicalPosition::new(500.0, 100.0), 1.0);
        assert!(allowed);
        assert_eq!(app.current_workspace_tab, Some(t_other));
        assert_eq!(
            app.terminal_viewport,
            Some(cshell_render::TerminalViewport::from_logical_rect(
                other_rect, 1.0
            ))
        );
    }

    #[test]
    fn request_termination_refuses_while_tab_close_queue_is_active_without_clearing_state() {
        let mut app = crate::DesktopApp::default();
        let tab = app.workspace.add(None, "Closing".into()).unwrap();
        let s1 = cshell_domain::SessionId::new();
        let s2 = cshell_domain::SessionId::new();
        app.workspace.sessions.insert(tab, s1);
        app.closing_workspace_tab = Some(crate::PendingWorkspaceTabClose {
            tab,
            session: s1,
            connection_id: 77,
        });
        app.view_model.terminate_pending = true;
        app.terminate_connection_id = Some(77);

        app.request_termination(s2);
        assert!(app.view_model.terminate_pending);
        assert_eq!(app.terminate_connection_id, Some(77));
        assert!(app.view_model.terminate_error.is_some());
        assert_eq!(
            app.closing_workspace_tab.map(|pending| pending.session),
            Some(s1)
        );
    }

    #[test]
    fn saved_local_session_snapshot_survives_catalog_edits_and_transfers_across_windows() {
        let mut windows = crate::DesktopWindows::default();
        windows.primary.workspace_loaded = true;
        windows.primary.workspace.writable = true;

        let profile_id = cshell_domain::ProfileId::new();
        let tab = windows
            .primary
            .workspace
            .add(Some(profile_id), "Ubuntu WSL".into())
            .unwrap();
        let session = cshell_domain::SessionId::new();
        windows.primary.workspace.sessions.insert(tab, session);
        windows.primary.pending_launch_local_program = Some((
            tab,
            crate::SessionLocalTarget {
                program: r"C:\Windows\System32\wsl.exe".into(),
                wsl_distro: Some("Ubuntu-24.04".into()),
            },
        ));
        windows.primary.record_observed_local_session_program(
            tab,
            session,
            Some(profile_id),
            "Ubuntu WSL",
            None,
        );

        assert_eq!(
            windows
                .primary
                .local_shell_dialect_and_distro_for_tab(Some(tab)),
            (
                crate::local_drop::LocalShellDialect::Wsl,
                Some("Ubuntu-24.04".to_owned()),
            )
        );

        // Transferring the tab moves the captured session target and removes it from source.
        let moved = windows.primary.take_session_local_target(tab);
        assert_eq!(
            moved,
            Some((
                session,
                crate::SessionLocalTarget {
                    program: r"C:\Windows\System32\wsl.exe".into(),
                    wsl_distro: Some("Ubuntu-24.04".into()),
                },
            ))
        );
        assert!(
            !windows
                .primary
                .session_local_programs
                .contains_key(&session)
        );

        // Absorbing a document without the closed session prunes stale entries.
        let (moved_session, moved_target) = moved.unwrap();
        windows
            .primary
            .session_local_programs
            .insert(moved_session, moved_target);
        windows.absorb(
            windows.primary.workspace.document.clone(),
            std::collections::BTreeMap::new(),
        );
        assert!(windows.primary.session_local_programs.is_empty());
    }

    #[test]
    fn drop_position_freezes_first_file_until_redraw_and_never_reuses_it() {
        let mut position = super::DropPosition::default();
        let local = Some(egui::pos2(750.0, 200.0));
        let ssh = Some(egui::pos2(300.0, 200.0));
        assert_eq!(position.take_for_frame(false, true, || ssh), ssh);
        position.capture(|| local);
        position.capture(|| ssh);
        assert_eq!(position.take_for_frame(true, true, || ssh), local);
        assert_eq!(position.take_for_frame(true, false, || ssh), None);
        position.capture(|| None);
        position.capture(|| ssh);
        assert_eq!(position.take_for_frame(true, false, || ssh), None);
        assert_eq!(position.take_for_frame(false, true, || local), local);
        assert_eq!(position.take_for_frame(false, false, || ssh), None);
    }

    #[test]
    fn trusted_drop_routing_separates_local_pane_sidebar_and_unknown_coordinates() {
        let g_ssh = cshell_domain::TabGroupId::new();
        let g_local = cshell_domain::TabGroupId::new();
        let t_ssh = cshell_domain::TabId::new();
        let t_local = cshell_domain::TabId::new();
        let ssh_rect = egui::Rect::from_min_max(egui::pos2(240.0, 40.0), egui::pos2(640.0, 500.0));
        let local_rect =
            egui::Rect::from_min_max(egui::pos2(640.0, 40.0), egui::pos2(1040.0, 500.0));
        let panes = vec![
            cshell_ui::WorkspacePaneView {
                group_id: g_ssh,
                tab_id: Some(t_ssh),
                rect: ssh_rect,
            },
            cshell_ui::WorkspacePaneView {
                group_id: g_local,
                tab_id: Some(t_local),
                rect: local_rect,
            },
        ];

        // 1) Trusted pointer inside the local split pane routes to local (never SSH).
        assert_eq!(
            crate::resolve_trusted_drop_pane(Some(egui::pos2(750.0, 200.0)), &panes),
            crate::DropTargetResolution::Pane {
                rect: local_rect,
                tab_id: Some(t_local),
            }
        );

        // 2) Trusted pointer over the sidebar (x < 240) lands outside all panes (no SSH upload).
        assert_eq!(
            crate::resolve_trusted_drop_pane(Some(egui::pos2(120.0, 200.0)), &panes),
            crate::DropTargetResolution::OutsidePanes
        );

        // 3) Unknown pointer (macOS/Linux) NEVER synthesizes the focused SSH pane center.
        assert_eq!(
            crate::resolve_trusted_drop_pane(None, &panes),
            crate::DropTargetResolution::UnknownLocation
        );
        assert_eq!(
            crate::resolve_trusted_drop_pane(None, &panes[..1]),
            crate::DropTargetResolution::UnknownLocation
        );
    }

    #[test]
    fn desktop_restart_reattach_uses_daemon_local_metadata_and_never_reads_edited_profile() {
        use std::path::PathBuf;
        use std::sync::{Arc, Mutex};

        let profile_id = cshell_domain::ProfileId::new();
        let session_with_meta = cshell_domain::SessionId::new();
        let session_legacy = cshell_domain::SessionId::new();

        // Simulate a saved Profile that was edited AFTER launch to point at `Debian`.
        let edited_catalog = crate::profile_connection::DesktopProfileCatalog {
            revision: 7,
            defaults: cshell_domain::TerminalDefaults::default(),
            folders: Vec::new(),
            profiles: Vec::new(),
            ssh_connections: Vec::new(),
            local_connections: vec![cshell_domain::LocalConnectionRecord {
                profile_id,
                program: r"C:\Windows\System32\wsl.exe".into(),
                args: vec!["-d".into(), "Debian".into()],
                cwd: cshell_domain::LocalWorkingDirectory::Home,
                env_overrides: std::collections::BTreeMap::new(),
                close_policy: cshell_domain::LocalClosePolicy::KeepAlive,
            }],
            themes: Vec::new(),
        };
        let profile_view = crate::profile_connection::DesktopProfileView {
            generation: 1,
            catalog: Some(edited_catalog),
            ..Default::default()
        };

        // 1) Brand-new DesktopApp reattaching to a running daemon session with launch metadata
        //    (`Ubuntu-24.04`) ignores the edited saved Profile (`Debian`) when dropping files.
        let mut restarted = crate::DesktopApp::default();
        restarted.workspace_loaded = true;
        restarted.workspace.writable = true;
        restarted.profiles = Some(
            crate::profile_connection::DesktopProfileConnection::for_view_test(
                profile_view.clone(),
            ),
        );
        let tab = restarted
            .workspace
            .add(Some(profile_id), "Dev Shell".into())
            .unwrap();
        restarted.workspace.select(tab);
        restarted.current_workspace_tab = Some(tab);
        restarted.workspace.sessions.insert(tab, session_with_meta);
        restarted.view_model.selected = Some(session_with_meta);

        let daemon_local_target = cshell_ipc::SessionLocalTarget {
            program: r"C:\Windows\System32\wsl.exe".into(),
            wsl_distro: Some("Ubuntu-24.04".into()),
        };
        let view_with_meta = Arc::new(Mutex::new(crate::daemon_connection::DesktopDaemonView {
            connected: true,
            session_id: Some(session_with_meta),
            session_profile_id: Some(profile_id),
            session_title: Some("Dev Shell".into()),
            session_local_target: Some(daemon_local_target.clone()),
            session_running: true,
            input_security: crate::daemon_input::DesktopInputSecurity::Terminal,
            sessions: Some(vec![cshell_ipc::SessionSummary {
                session_id: session_with_meta.as_uuid().as_bytes().to_vec(),
                profile_id: Some(profile_id.as_uuid().as_bytes().to_vec()),
                title: "Dev Shell".into(),
                running: true,
                local_target: Some(daemon_local_target.clone()),
                ..Default::default()
            }]),
            ..Default::default()
        }));
        let (conn_meta, mut rx_meta) =
            crate::daemon_connection::DesktopDaemonConnection::for_input_test(Arc::clone(
                &view_with_meta,
            ));
        restarted.daemon = Some(conn_meta);
        restarted.sync_opened_sessions(&view_with_meta.lock().unwrap().clone());
        restarted.record_observed_local_session_program(
            tab,
            session_with_meta,
            Some(profile_id),
            "Dev Shell",
            Some(&daemon_local_target),
        );

        let (dialect, distro) = restarted.local_shell_dialect_and_distro_for_tab(Some(tab));
        assert_eq!(
            (dialect, distro.as_deref()),
            (
                crate::local_drop::LocalShellDialect::Wsl,
                Some("Ubuntu-24.04")
            )
        );

        assert!(restarted.handle_local_terminal_drop(
            Some(tab),
            dialect,
            distro.as_deref(),
            &[PathBuf::from(
                r"\\wsl.localhost\Ubuntu-24.04\home\dev\app.rs"
            )],
            false,
            1.0,
        ));
        assert_eq!(
            rx_meta.try_recv().unwrap().action,
            cshell_domain::InputAction::Paste {
                text: "/home/dev/app.rs ".to_owned(),
                bracketed: true,
            }
        );

        // A path from the edited Profile's distro (`Debian`) must be rejected instead of
        // matching the edited Profile!
        assert!(!restarted.handle_local_terminal_drop(
            Some(tab),
            dialect,
            distro.as_deref(),
            &[PathBuf::from(r"\\wsl.localhost\Debian\home\dev\app.rs")],
            false,
            1.0,
        ));
        assert!(rx_meta.try_recv().is_err());
        assert!(
            restarted
                .view_model
                .input_warning
                .as_deref()
                .is_some_and(
                    |warning| warning.contains("Debian") && warning.contains("Ubuntu-24.04")
                ),
            "unexpected warning: {:?}",
            restarted.view_model.input_warning
        );

        // 2) Brand-new DesktopApp reattaching to a legacy daemon (`local_target == None`)
        //    must NEVER fall back to reading the mutable saved Profile (`Debian`).
        let mut legacy = crate::DesktopApp::default();
        legacy.workspace_loaded = true;
        legacy.workspace.writable = true;
        legacy.profiles =
            Some(crate::profile_connection::DesktopProfileConnection::for_view_test(profile_view));
        let legacy_tab = legacy
            .workspace
            .add(Some(profile_id), "Dev Shell".into())
            .unwrap();
        legacy.workspace.select(legacy_tab);
        legacy.current_workspace_tab = Some(legacy_tab);
        legacy.workspace.sessions.insert(legacy_tab, session_legacy);
        legacy.record_observed_local_session_program(
            legacy_tab,
            session_legacy,
            Some(profile_id),
            "Dev Shell",
            None,
        );
        assert!(legacy.session_local_programs.is_empty());
        let (_legacy_dialect, legacy_distro) =
            legacy.local_shell_dialect_and_distro_for_tab(Some(legacy_tab));
        assert_eq!(
            legacy_distro, None,
            "reattaching without daemon launch metadata must never read WSL distro from edited Profile"
        );
    }

    #[test]
    fn renderer_recovery_prefers_hardware_after_transient_error_and_falls_back_on_rapid_failures() {
        let mut recovery = crate::RendererRecoveryState::default();
        let t0 = std::time::Instant::now();
        recovery.note_ready(t0);
        assert!(!recovery.prefer_software(false));

        // An isolated error after stable operation must recover back onto hardware GPU.
        let t1 = t0 + std::time::Duration::from_secs(60);
        recovery.note_failure(t1);
        assert!(recovery.is_recovering());
        assert!(!recovery.prefer_software(false));
        // E2E software-recovery gate still forces software recovery when requested.
        assert!(recovery.prefer_software(true));

        // Second rapid failure within 5s still tries hardware once more.
        recovery.note_ready(t1 + std::time::Duration::from_secs(1));
        recovery.note_failure(t1 + std::time::Duration::from_secs(2));
        assert!(!recovery.prefer_software(false));

        // Third rapid failure escalates to software fallback to prevent an endless crash loop.
        recovery.note_ready(t1 + std::time::Duration::from_secs(3));
        recovery.note_failure(t1 + std::time::Duration::from_secs(4));
        assert!(recovery.prefer_software(false));

        // Once recovered and running stably past the rapid window, a later isolated failure resets.
        let t_stable = t1 + std::time::Duration::from_secs(10);
        recovery.note_ready(t_stable);
        recovery.note_failure(t_stable + std::time::Duration::from_secs(30));
        assert!(!recovery.prefer_software(false));
    }

    #[test]
    fn log_surface_scrollback_does_not_ping_pong_cursor_blink_redraws() {
        use cshell_terminal::TerminalEngine;
        let session = cshell_domain::SessionId::new();
        let mut snapshot =
            cshell_terminal::ProbeTerminalEngine::new(cshell_domain::TerminalSize::cells(24, 80))
                .snapshot();
        snapshot.generation = 7;
        snapshot.cursor_appearance = cshell_terminal::CursorAppearance {
            shape: cshell_terminal::CursorShape::Block,
            blinking: true,
            ..cshell_terminal::CursorAppearance::default()
        };
        let shared = std::sync::Arc::new(std::sync::Mutex::new(
            crate::daemon_connection::DesktopDaemonView {
                connected: true,
                session_id: Some(session),
                snapshot: Some(std::sync::Arc::new(snapshot)),
                ..Default::default()
            },
        ));
        let (daemon, _rx) =
            crate::daemon_connection::DesktopDaemonConnection::for_input_test(shared);
        let mut app = crate::DesktopApp::default();
        app.window_active = true;
        app.daemon = Some(daemon);
        app.view_model.selected = Some(session);
        app.view_model.daemon_connected = true;

        let now = std::time::Instant::now();
        // Live terminal initializes blinking cursor cleanly.
        let _ = app.poll_primary_terminal(now);
        assert!(app.cursor_blink.next_toggle().is_some());
        // Steady-state live terminal does not keep requesting redraws before next toggle.
        assert!(!app.poll_primary_terminal(now));

        // Entering scrollback (`log_surface = Some(...)`) disables cursor blink once,
        // and subsequent ticks must NOT ping-pong cursor_blink back to Some/None.
        app.log_surface = Some(cshell_render::LogSurfaceModel::new(0));
        let first_poll = app.poll_primary_terminal(now);
        let first_clear = app.cursor_blink.synchronize(None, false, now);
        assert!(first_poll || first_clear);
        assert!(app.cursor_blink.next_toggle().is_none());

        let second_poll = app.poll_primary_terminal(now);
        let second_clear = app.cursor_blink.synchronize(None, false, now);
        assert!(
            !second_poll && !second_clear,
            "scrollback must not trigger an infinite cursor_blink redraw loop"
        );

        // Returning to live terminal cleanly restores cursor blinking.
        app.log_surface = None;
        assert!(app.poll_primary_terminal(now));
        assert!(app.cursor_blink.next_toggle().is_some());
    }
}
mod connection_diagnostics;
