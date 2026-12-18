use cshell_domain::SessionId;
use cshell_render::TerminalSelection;
use cshell_terminal::{CellWidth, FrameSnapshot};
use std::time::{Duration, Instant};

const MAX_ACCESSIBLE_ROWS: u16 = 200;
const MAX_ACCESSIBLE_COLS: u16 = 240;
const MAX_ACCESSIBLE_BYTES: usize = 32 * 1024;
pub(crate) const ACCESSIBILITY_PUBLISH_INTERVAL: Duration = Duration::from_millis(250);

struct VisibleText {
    value: String,
    truncated: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct PublishedKey {
    session_id: Option<SessionId>,
    generation: Option<u64>,
    cursor: Option<(u16, u16)>,
    selection: Option<TerminalSelection>,
}

/// Caches and throttles terminal AccessKit updates so incidental Windows UIA
/// activation does not rescan 32 KiB of terminal cells and raise synchronous
/// cross-process `UiaRaiseAutomationPropertyChangedEvent` RPCs on every frame.
#[derive(Debug, Default)]
pub struct TerminalAccessibilityState {
    last_key: Option<PublishedKey>,
    last_publish: Option<Instant>,
    cached_value: Option<String>,
    cached_description: String,
}

impl TerminalAccessibilityState {
    pub fn invalidate(&mut self) {
        self.last_key = None;
        self.last_publish = None;
    }

    pub fn publish(
        &mut self,
        context: &egui::Context,
        rect: egui::Rect,
        session_id: Option<SessionId>,
        snapshot: Option<&FrameSnapshot>,
        selection: Option<TerminalSelection>,
        now: Instant,
    ) {
        if !rect.is_positive() {
            return;
        }
        let mut pending_delay = None;
        context.accesskit_node_builder(terminal_node_id(), |node| {
            let key = PublishedKey {
                session_id,
                generation: snapshot.map(|snapshot| snapshot.generation),
                cursor: snapshot.map(|snapshot| (snapshot.cursor_row, snapshot.cursor_col)),
                selection,
            };
            let needs_refresh = if self.last_key.is_none() {
                true
            } else if self.last_key == Some(key) {
                false
            } else if let Some(last_publish) = self.last_publish {
                let elapsed = now.saturating_duration_since(last_publish);
                if elapsed >= ACCESSIBILITY_PUBLISH_INTERVAL {
                    true
                } else {
                    pending_delay = Some(ACCESSIBILITY_PUBLISH_INTERVAL.saturating_sub(elapsed));
                    false
                }
            } else {
                true
            };

            if needs_refresh {
                let (value, description) = build_terminal_accessible_payload(snapshot, selection);
                self.cached_value = value;
                self.cached_description = description;
                self.last_key = Some(key);
                self.last_publish = Some(now);
            }

            populate_terminal_node(
                node,
                rect,
                self.cached_value.as_deref(),
                &self.cached_description,
            );
        });
        if let Some(delay) = pending_delay {
            context.request_repaint_after(delay);
        }
    }
}

pub fn terminal_node_id() -> egui::Id {
    egui::Id::new("cshell-terminal-surface")
}

fn build_terminal_accessible_payload(
    snapshot: Option<&FrameSnapshot>,
    selection: Option<TerminalSelection>,
) -> (Option<String>, String) {
    if let Some(snapshot) = snapshot {
        let visible = visible_text(snapshot);
        let mut description = format!(
            "光标：第 {} 行，第 {} 列",
            snapshot.cursor_row.saturating_add(1),
            snapshot.cursor_col.saturating_add(1),
        );
        if let Some(selection) = selection {
            description.push_str(&format!(
                "；已选中：第 {} 行第 {} 列至第 {} 行第 {} 列",
                selection.anchor.row.saturating_add(1),
                selection.anchor.column.saturating_add(1),
                selection.focus.row.saturating_add(1),
                selection.focus.column.saturating_add(1),
            ));
        }
        if visible.truncated {
            description.push_str("；可访问内容已截断为当前屏幕的一部分");
        }
        (Some(visible.value), description)
    } else {
        (None, "尚无终端内容".to_owned())
    }
}

fn populate_terminal_node(
    node: &mut egui::accesskit::Node,
    rect: egui::Rect,
    value: Option<&str>,
    description: &str,
) {
    node.set_role(egui::accesskit::Role::Terminal);
    node.set_label("终端");
    node.add_action(egui::accesskit::Action::Focus);
    node.set_bounds(egui::accesskit::Rect {
        x0: f64::from(rect.min.x),
        y0: f64::from(rect.min.y),
        x1: f64::from(rect.max.x),
        y1: f64::from(rect.max.y),
    });
    if let Some(value) = value {
        node.set_value(value);
    }
    node.set_description(description);
}

/// Publish only the visible screen, and only when a platform accessibility
/// client has activated egui's AccessKit tree for this frame.
#[cfg_attr(not(test), allow(dead_code))]
pub fn add_terminal_node(
    context: &egui::Context,
    rect: egui::Rect,
    snapshot: Option<&FrameSnapshot>,
    selection: Option<TerminalSelection>,
) {
    if !rect.is_positive() {
        return;
    }
    context.accesskit_node_builder(terminal_node_id(), |node| {
        let (value, description) = build_terminal_accessible_payload(snapshot, selection);
        populate_terminal_node(node, rect, value.as_deref(), &description);
    });
}

fn visible_text(snapshot: &FrameSnapshot) -> VisibleText {
    let mut value = String::new();
    let rows = snapshot.rows.min(MAX_ACCESSIBLE_ROWS);
    let cols = snapshot.cols.min(MAX_ACCESSIBLE_COLS);
    let mut truncated = rows < snapshot.rows || cols < snapshot.cols;
    'rows: for row in 0..rows {
        if row > 0 {
            if value.len() == MAX_ACCESSIBLE_BYTES {
                truncated = true;
                break;
            }
            value.push('\n');
        }
        let Some(cells) = snapshot.row(row) else {
            truncated = true;
            break;
        };
        let mut last_non_space = value.len();
        for cell in cells.iter().take(usize::from(cols)) {
            if matches!(
                cell.width,
                CellWidth::WideSpacer | CellWidth::LeadingWideSpacer
            ) {
                continue;
            }
            for character in cell.characters() {
                if value.len() + character.len_utf8() > MAX_ACCESSIBLE_BYTES {
                    value.truncate(last_non_space);
                    truncated = true;
                    break 'rows;
                }
                value.push(character);
                if character != ' ' {
                    last_non_space = value.len();
                }
            }
        }
        value.truncate(last_non_space);
    }
    VisibleText { value, truncated }
}

#[cfg(test)]
mod tests {
    use super::{MAX_ACCESSIBLE_BYTES, add_terminal_node, visible_text};
    use cshell_domain::TerminalSize;
    use cshell_terminal::{Cell, CellWidth, ProbeTerminalEngine, Style, TerminalEngine};

    #[test]
    fn visible_text_preserves_graphemes_without_wide_spacers_or_padding() {
        let mut snapshot = ProbeTerminalEngine::new(TerminalSize::cells(2, 5)).snapshot();
        snapshot.cells[0] =
            Cell::with_zerowidth('e', ['\u{301}'], CellWidth::Single, Style::default());
        snapshot.cells[1] = Cell::new('界', CellWidth::Wide, Style::default());
        snapshot.cells[2] = Cell::new(' ', CellWidth::WideSpacer, Style::default());
        snapshot.cells[5] = Cell::new('B', CellWidth::Single, Style::default());
        let text = visible_text(&snapshot);
        assert_eq!(text.value, "e\u{301}界\nB");
        assert!(!text.truncated);
    }

    #[test]
    fn visible_text_caps_large_snapshots_at_utf8_boundaries() {
        let mut snapshot = ProbeTerminalEngine::new(TerminalSize::cells(200, 240)).snapshot();
        snapshot.cells.fill(Cell::with_zerowidth(
            '界',
            ['\u{301}'],
            CellWidth::Single,
            Style::default(),
        ));
        let text = visible_text(&snapshot);
        assert!(text.truncated);
        assert!(text.value.len() <= MAX_ACCESSIBLE_BYTES);
        assert!(text.value.is_char_boundary(text.value.len()));
    }

    #[test]
    fn visible_text_ignores_missing_or_hidden_rows() {
        let mut snapshot = ProbeTerminalEngine::new(TerminalSize::cells(3, 2)).snapshot();
        snapshot.cells[0] = Cell::new('A', CellWidth::Single, Style::default());
        snapshot.cells.truncate(2);
        let text = visible_text(&snapshot);
        assert_eq!(text.value, "A\n");
        assert!(text.truncated);
    }

    #[test]
    fn terminal_node_is_emitted_only_after_accessibility_activation() {
        let context = egui::Context::default();
        let snapshot = ProbeTerminalEngine::new(TerminalSize::cells(1, 2)).snapshot();
        let rect = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(80.0, 20.0));
        let mut inactive = context.run_ui(egui::RawInput::default(), |ui| {
            add_terminal_node(ui.ctx(), rect, Some(&snapshot), None);
        });
        assert!(inactive.platform_output.accesskit_update.is_none());
        inactive.textures_delta.clear();

        context.enable_accesskit();
        let mut active = context.run_ui(egui::RawInput::default(), |ui| {
            add_terminal_node(ui.ctx(), rect, Some(&snapshot), None);
        });
        active.textures_delta.clear();
        let Some(update) = active.platform_output.accesskit_update else {
            panic!("activated accessibility should emit a tree update");
        };
        let Some((_, terminal)) = update
            .nodes
            .iter()
            .find(|(_, node)| node.role() == egui::accesskit::Role::Terminal)
        else {
            panic!("terminal node should be in the active accessibility tree");
        };
        assert_eq!(terminal.label(), Some("终端"));
        assert_eq!(terminal.value(), Some(""));
        assert!(terminal.supports_action(egui::accesskit::Action::Focus));
        assert!(terminal.bounds().is_some());
    }

    #[test]
    fn terminal_accessibility_state_throttles_rapid_updates_and_flushes_after_interval() {
        let context = egui::Context::default();
        context.enable_accesskit();
        let rect = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(80.0, 20.0));
        let session = cshell_domain::SessionId::new();
        let mut state = super::TerminalAccessibilityState::default();
        let t0 = std::time::Instant::now();

        let make_snapshot = |generation: u64, ch: char| {
            let mut snapshot = ProbeTerminalEngine::new(TerminalSize::cells(1, 2)).snapshot();
            snapshot.generation = generation;
            snapshot.cells[0] = Cell::new(ch, CellWidth::Single, Style::default());
            snapshot
        };
        let extract_value = |output: &egui::FullOutput| -> Option<String> {
            output
                .platform_output
                .accesskit_update
                .as_ref()
                .and_then(|update| {
                    update
                        .nodes
                        .iter()
                        .find(|(_, node)| node.role() == egui::accesskit::Role::Terminal)
                        .and_then(|(_, node)| node.value().map(str::to_owned))
                })
        };

        let s1 = make_snapshot(1, 'A');
        let mut out1 = context.run_ui(egui::RawInput::default(), |ui| {
            state.publish(ui.ctx(), rect, Some(session), Some(&s1), None, t0);
        });
        assert_eq!(extract_value(&out1).as_deref(), Some("A"));
        out1.textures_delta.clear();

        // Rapid update within throttle window keeps previous value (avoiding UIA RPC storm)
        // and schedules a delayed flush repaint.
        let s2 = make_snapshot(2, 'B');
        let mut out2 = context.run_ui(egui::RawInput::default(), |ui| {
            state.publish(
                ui.ctx(),
                rect,
                Some(session),
                Some(&s2),
                None,
                t0 + std::time::Duration::from_millis(10),
            );
        });
        assert_eq!(extract_value(&out2).as_deref(), Some("A"));
        let delay = out2.viewport_output[&egui::ViewportId::ROOT].repaint_delay;
        assert!(
            delay <= super::ACCESSIBILITY_PUBLISH_INTERVAL,
            "throttled update should schedule a bounded flush repaint, got {delay:?}"
        );
        out2.textures_delta.clear();

        // Once the throttle interval elapses, the updated terminal text flushes.
        let mut out3 = context.run_ui(egui::RawInput::default(), |ui| {
            state.publish(
                ui.ctx(),
                rect,
                Some(session),
                Some(&s2),
                None,
                t0 + super::ACCESSIBILITY_PUBLISH_INTERVAL,
            );
        });
        assert_eq!(extract_value(&out3).as_deref(), Some("B"));
        out3.textures_delta.clear();

        // Invalidation (InitialTreeRequested) flushes immediately regardless of interval.
        state.invalidate();
        let s3 = make_snapshot(3, 'C');
        let mut out4 = context.run_ui(egui::RawInput::default(), |ui| {
            state.publish(
                ui.ctx(),
                rect,
                Some(session),
                Some(&s3),
                None,
                t0 + super::ACCESSIBILITY_PUBLISH_INTERVAL + std::time::Duration::from_millis(5),
            );
        });
        assert_eq!(extract_value(&out4).as_deref(), Some("C"));
        out4.textures_delta.clear();
    }
}
