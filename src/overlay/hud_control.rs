//! Phase 1 macOS Control HUD state model, FIFO task queue, MCP action readout,
//! and click-through onscreen target highlight geometry.

use std::collections::VecDeque;

use crate::{
    config::HudStyle,
    control::Action,
    desktop::{MouseButton, Rect},
    overlay::{HudPhase, PillState, ReviewPrompt},
};

/// Emerald accent (#10B981) used for active status dot, target highlight box,
/// and the non-overlapping DeskDive · Clicking micro-tag.
pub const EMERALD_RGB: (u8, u8, u8) = (0x10, 0xB9, 0x81);
/// 6% emerald tint fill inside the onscreen target highlight box.
pub const EMERALD_TINT_ALPHA: u8 = 15; // round(255 * 0.06)
/// Amber accent (#F59E0B) used for Paused and Confirm Gate indicators.
pub const AMBER_RGB: (u8, u8, u8) = (0xF5, 0x9E, 0x0B);
/// Vertical gap in logical points between target highlight box and micro-tag.
pub const TARGET_TAG_GAP_PT: i32 = 5;
/// Rounded box stroke width in logical points.
pub const TARGET_BOX_STROKE_PT: f32 = 2.0;
/// Rounded box corner radius in logical points.
pub const TARGET_BOX_RADIUS_PT: f32 = 6.0;

/// Single queued user task waiting to run after the active task finishes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QueuedTask {
    pub id: u64,
    pub prompt: String,
}

/// Clean FIFO task queue for standalone DeskDive sessions.
/// Queued tasks run automatically in order once the active task completes.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TaskQueue {
    next_id: u64,
    items: VecDeque<QueuedTask>,
}

impl TaskQueue {
    pub fn new() -> Self {
        Self {
            next_id: 1,
            items: VecDeque::new(),
        }
    }

    /// Enqueue a task prompt. Trims surrounding whitespace and ignores empty prompts.
    pub fn enqueue(&mut self, prompt: impl Into<String>) -> Option<QueuedTask> {
        let trimmed = prompt.into().trim().to_owned();
        if trimmed.is_empty() {
            return None;
        }
        if self.next_id == 0 {
            self.next_id = 1;
        }
        let task = QueuedTask {
            id: self.next_id,
            prompt: trimmed,
        };
        self.next_id = self.next_id.saturating_add(1);
        self.items.push_back(task.clone());
        Some(task)
    }

    /// Remove a queued task by its stable ID.
    pub fn remove(&mut self, id: u64) -> Option<QueuedTask> {
        let pos = self.items.iter().position(|t| t.id == id)?;
        self.items.remove(pos)
    }

    /// Remove a queued task by its 0-based display index.
    pub fn remove_at(&mut self, index: usize) -> Option<QueuedTask> {
        self.items.remove(index)
    }

    /// Pop the next task in FIFO order.
    pub fn pop_next(&mut self) -> Option<QueuedTask> {
        self.items.pop_front()
    }

    /// Snapshot of queued tasks in execution order.
    pub fn list(&self) -> Vec<QueuedTask> {
        self.items.iter().cloned().collect()
    }

    pub fn len(&self) -> usize {
        self.items.len()
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    pub fn clear(&mut self) {
        self.items.clear();
    }
}

/// 5 core operational states matching deskdive-hud-states-v3.png.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HudControlState {
    /// State 01 · LAUNCHER / IDLE — frosted capsule pill (~392x40), hollow idle
    /// ring, "Ask DeskDive…" text input, ⌥Space hint, monochrome mic toggle.
    LauncherIdle {
        draft: String,
        voice_phase2_notice: bool,
    },
    /// State 02 · ACTIVE — top-right 40px frosted capsule pill with emerald dot,
    /// live action readout, Pause & Annotate hook, Take Control, Stop, chevron.
    Active {
        action_readout: String,
        last_completed: Option<String>,
    },
    /// State 03 · PAUSED / USER IN CONTROL — amber dot, "Paused — You have control",
    /// primary dark Resume button, muted Stop button.
    PausedUserControl,
    /// State 04 · CONFIRM GATE — compact 14px-radius card with amber dot +
    /// "Confirm action", app tag, literal gated action/target, Allow / Take Control / Deny.
    ConfirmGate {
        app_name: Option<String>,
        action_summary: String,
    },
    /// State 05 · EXPANDED DRAWER + TASK QUEUE (no mini screen-preview thumbnail) —
    /// locked 40px Active header, 2-line live log, 1px hairline, QUEUE · N list with
    /// remove buttons, and bottom "Queue next task…" input + mic toggle.
    ExpandedDrawer {
        action_readout: String,
        last_completed: Option<String>,
        queue: Vec<QueuedTask>,
    },
}

impl HudControlState {
    /// Derive the visual control HUD state from the underlying session PillState
    /// and Phase 1 HUD metadata.
    pub fn from_session(
        pill: &PillState,
        drawer_expanded: bool,
        action_readout: Option<&str>,
        last_completed: Option<&str>,
        queue: &[QueuedTask],
        draft: &str,
        voice_phase2_notice: bool,
    ) -> Self {
        match pill {
            PillState::Ready
            | PillState::Listening
            | PillState::Editing
            | PillState::Terminated => Self::LauncherIdle {
                draft: draft.to_owned(),
                voice_phase2_notice,
            },
            PillState::Paused => Self::PausedUserControl,
            PillState::Reviewing(prompt) => Self::from_review(prompt),
            PillState::Running => {
                let readout = action_readout
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("Working…")
                    .to_owned();
                let completed = last_completed
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned);
                if drawer_expanded {
                    Self::ExpandedDrawer {
                        action_readout: readout,
                        last_completed: completed,
                        queue: queue.to_vec(),
                    }
                } else {
                    Self::Active {
                        action_readout: readout,
                        last_completed: completed,
                    }
                }
            }
        }
    }

    fn from_review(prompt: &ReviewPrompt) -> Self {
        let app_name = prompt
            .details
            .application
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        let action_summary = prompt.details.fallback_summary();
        Self::ConfirmGate {
            app_name,
            action_summary,
        }
    }
}

/// Determine whether the macOS Control HUD should be visible in MCP mode.
/// Non-headless MCP sessions with screen capture enabled always keep the HUD
/// visible unless the user explicitly selected HudStyle::TrayOnly.
pub fn mcp_hud_should_be_visible(headless: bool, can_capture: bool, style: HudStyle) -> bool {
    !headless && can_capture && style != HudStyle::TrayOnly
}

/// Format a concise live action readout for the State 02 / State 05 pill header.
pub fn format_action_readout(phase: Option<HudPhase>, target: Option<&str>) -> String {
    let verb = match phase {
        Some(HudPhase::Thinking) => "Thinking",
        Some(HudPhase::Locating) => "Locating",
        Some(HudPhase::Moving) => "Moving to",
        Some(HudPhase::Clicking) => "Clicking",
        Some(HudPhase::Dragging) => "Dragging",
        Some(HudPhase::Scrolling) => "Scrolling",
        Some(HudPhase::Typing) => "Typing",
        Some(HudPhase::Checking) => "Checking",
        None => "Working",
    };
    match target.map(str::trim).filter(|s| !s.is_empty()) {
        Some(label) => format!("{verb} \"{label}\"…"),
        None => format!("{verb}…"),
    }
}

/// Map a desktop actuation Action (from MCP desktop_act or standalone motor)
/// to a HudPhase, human-readable readout, and micro-tag verb.
pub fn mcp_action_readout(action: &Action) -> (HudPhase, String, &'static str) {
    match action {
        Action::Move { .. } => (
            HudPhase::Moving,
            "Moving pointer…".into(),
            "DeskDive · Moving",
        ),
        Action::Click {
            button: MouseButton::Right,
            ..
        } => (
            HudPhase::Clicking,
            "Right-clicking target…".into(),
            "DeskDive · Clicking",
        ),
        Action::Click { count, .. } if *count >= 2 => (
            HudPhase::Clicking,
            "Double-clicking target…".into(),
            "DeskDive · Clicking",
        ),
        Action::Click { .. } => (
            HudPhase::Clicking,
            "Clicking target…".into(),
            "DeskDive · Clicking",
        ),
        Action::Drag { .. } => (
            HudPhase::Dragging,
            "Dragging selection…".into(),
            "DeskDive · Dragging",
        ),
        Action::Scroll { .. } => (
            HudPhase::Scrolling,
            "Scrolling view…".into(),
            "DeskDive · Scrolling",
        ),
        Action::Text(text) => {
            let preview: String = text.chars().take(24).collect();
            let readout = if preview.trim().is_empty() {
                "Typing text…".into()
            } else {
                format!("Typing \"{preview}\"…")
            };
            (HudPhase::Typing, readout, "DeskDive · Typing")
        }
        Action::Key { chord } => {
            let joined = chord.join("+");
            let readout = if joined.is_empty() {
                "Pressing key…".into()
            } else {
                format!("Pressing {joined}…")
            };
            (HudPhase::Typing, readout, "DeskDive · Typing")
        }
        Action::Inspect { .. } => (
            HudPhase::Locating,
            "Inspecting target…".into(),
            "DeskDive · Inspecting",
        ),
        Action::Wait(_) | Action::WaitUntil { .. } => {
            (HudPhase::Checking, "Waiting…".into(), "DeskDive · Checking")
        }
        Action::Stop => (
            HudPhase::Checking,
            "Stopping…".into(),
            "DeskDive · Stopping",
        ),
        Action::Circle { .. }
        | Action::Box { .. }
        | Action::Arrow { .. }
        | Action::Label { .. }
        | Action::Clear => (
            HudPhase::Locating,
            "Updating overlay…".into(),
            "DeskDive · Highlighting",
        ),
    }
}

/// Compute the non-overlapping screen rectangle for the DeskDive · Clicking
/// micro-tag anchored 5px below a target highlight box (flipping above the
/// box if placing it below would clip off the bottom of the workspace).
pub fn micro_tag_rect(
    target_box: Rect,
    workspace: Rect,
    tag_width: u32,
    tag_height: u32,
    scale: f32,
) -> Rect {
    let gap = (TARGET_TAG_GAP_PT as f32 * scale.max(1.0)).round() as i32;
    let below_y = target_box
        .y
        .saturating_add_unsigned(target_box.height)
        .saturating_add(gap);
    let workspace_bottom = workspace.y.saturating_add_unsigned(workspace.height);
    let y = if below_y.saturating_add_unsigned(tag_height) <= workspace_bottom {
        below_y
    } else {
        target_box
            .y
            .saturating_sub(gap)
            .saturating_sub_unsigned(tag_height)
            .max(workspace.y)
    };
    let max_x = workspace
        .x
        .saturating_add_unsigned(workspace.width.saturating_sub(tag_width));
    let x = target_box.x.clamp(workspace.x, max_x);
    Rect {
        x,
        y,
        width: tag_width,
        height: tag_height,
    }
}

/// Format a compact relative age for the persistent HUD idle readout (e.g. "4s ago", "2m ago").
pub fn format_relative_age(elapsed: std::time::Duration) -> String {
    let secs = elapsed.as_secs();
    if secs < 60 {
        format!("{secs}s ago")
    } else if secs < 3600 {
        format!("{}m ago", secs / 60)
    } else {
        format!("{}h ago", secs / 3600)
    }
}

fn past_tense_action(action: &str) -> String {
    let trimmed = action.trim();
    if let Some(rest) = trimmed.strip_prefix("key ") {
        return format!("Pressed {rest}");
    }
    match trimmed {
        "observe" => "Checked screen".into(),
        "click" => "Clicked".into(),
        "move" => "Moved mouse".into(),
        "type" => "Typed".into(),
        "scroll" => "Scrolled".into(),
        "drag" => "Dragged".into(),
        "focus" => "Focused window".into(),
        "launch" => "Opened app".into(),
        "open url" => "Opened URL".into(),
        "paste" => "Pasted".into(),
        "annotate" => "Annotated screen".into(),
        "note" => "Updated note".into(),
        "teleprompter" => "Updated teleprompter".into(),
        other => format!("Ran {other}"),
    }
}

fn present_participle_action(action: &str) -> String {
    let trimmed = action.trim();
    if let Some(rest) = trimmed.strip_prefix("key ") {
        return format!("Pressing {rest}");
    }
    match trimmed {
        "observe" => "Looking at screen".into(),
        "click" => "Clicking".into(),
        "move" => "Moving mouse".into(),
        "type" => "Typing".into(),
        "scroll" => "Scrolling".into(),
        "drag" => "Dragging".into(),
        "focus" => "Focusing window".into(),
        "launch" => "Opening app".into(),
        "open url" => "Opening URL".into(),
        "paste" => "Pasting".into(),
        "annotate" => "Annotating screen".into(),
        "note" => "Posting note".into(),
        "teleprompter" => "Updating teleprompter".into(),
        other => other.to_owned(),
    }
}

/// Format the persistent HUD idle readout when no agent work is active, e.g.:
/// "Ready · Clicked 4s ago"
pub fn format_idle_status(
    last_action: Option<&str>,
    elapsed: Option<std::time::Duration>,
) -> String {
    format_idle_status_with_pin(last_action, elapsed, None)
}

/// Format the persistent HUD idle readout with optional PID-pin summary, e.g.:
/// "Ready · Pinned: 3 apps · Clicked 4s ago"
pub fn format_idle_status_with_pin(
    last_action: Option<&str>,
    elapsed: Option<std::time::Duration>,
    pin: Option<&crate::control::pin::PinSummary>,
) -> String {
    let mut parts = vec!["Ready".to_owned()];
    if let Some(summary) = pin {
        let total = summary.procs.len();
        let noun = if total == 1 { "app" } else { "apps" };
        if summary.all_exited {
            parts.push(format!("Pinned: 0/{total} {noun} (all exited)"));
        } else {
            parts.push(format!("Pinned: {total} {noun}"));
        }
    }
    if let Some(action) = last_action.map(str::trim).filter(|s| !s.is_empty()) {
        let past = past_tense_action(action);
        match elapsed {
            Some(age) => parts.push(format!("{past} {}", format_relative_age(age))),
            None => parts.push(past),
        }
    }
    parts.join(" · ")
}

/// Format the persistent HUD active readout with optional PID-pin summary, e.g.:
/// "Working · Looking at screen…" or "Working…"
pub fn format_active_status_with_pin(
    current_action: Option<&str>,
    pin: Option<&crate::control::pin::PinSummary>,
) -> String {
    let base = match current_action.map(str::trim).filter(|s| !s.is_empty()) {
        Some(action) => format!("Working · {}…", present_participle_action(action)),
        None => "Working…".to_owned(),
    };
    match pin {
        Some(summary) => {
            let total = summary.procs.len();
            let noun = if total == 1 { "app" } else { "apps" };
            format!("{base} · Pinned: {total} {noun}")
        }
        None => base,
    }
}

/// Derive a concise action label for an MCP tool call (used in persistent HUD readout).
pub fn mcp_short_action_label(name: &str, args: &serde_json::Value) -> String {
    match name {
        "desktop_observe" => "observe".into(),
        "desktop_act" => {
            let act = args.get("action").and_then(|v| v.as_object());
            if let Some(obj) = act {
                if obj.contains_key("click") {
                    return "click".into();
                }
                if obj.contains_key("scroll") {
                    return "scroll".into();
                }
                if obj.contains_key("drag") {
                    return "drag".into();
                }
                if obj.contains_key("move") {
                    return "move".into();
                }
                if let Some(key) = obj.get("key") {
                    if let Some(chord) = key.get("chord").and_then(|v| v.as_array()) {
                        let joined = chord
                            .iter()
                            .filter_map(|v| v.as_str())
                            .collect::<Vec<_>>()
                            .join("+");
                        if !joined.is_empty() {
                            return format!("key {joined}");
                        }
                    }
                    return "key".into();
                }
                if obj.contains_key("text") {
                    return "type".into();
                }
                if obj.contains_key("wait") {
                    return "wait".into();
                }
            }
            "act".into()
        }
        "overlay_annotate" => "annotate".into(),
        "overlay_agent_note" => "agent note".into(),
        "overlay_teleprompter" => "teleprompter".into(),
        other => other.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::overlay::{ReviewAction, ReviewDetails};
    use std::sync::Arc;
    use tokio::time::Instant;

    #[test]
    fn task_queue_fifo_enqueue_remove_pop_and_empty() {
        let mut q = TaskQueue::new();
        assert!(q.is_empty());
        assert_eq!(q.len(), 0);
        assert_eq!(q.enqueue("   "), None);

        let t1 = q.enqueue("Rotate Staging Webhook key").unwrap();
        let t2 = q.enqueue("  Export last 30 days of deploy logs  ").unwrap();
        let t3 = q.enqueue("Open Safari").unwrap();
        assert_eq!(q.len(), 3);
        assert_eq!(t2.prompt, "Export last 30 days of deploy logs");

        // Remove middle item by ID
        let removed = q.remove(t2.id).unwrap();
        assert_eq!(removed.id, t2.id);
        assert_eq!(q.len(), 2);
        assert_eq!(q.remove(9999), None);

        // FIFO order preserved
        assert_eq!(q.pop_next().unwrap().id, t1.id);
        assert_eq!(q.pop_next().unwrap().id, t3.id);
        assert!(q.is_empty());
        assert_eq!(q.pop_next(), None);
    }

    #[test]
    fn hud_control_state_covers_all_five_v3_states() {
        let mut q = TaskQueue::new();
        let queued = q.enqueue("Rotate Staging Webhook key").unwrap();
        let list = q.list();

        // State 01: Launcher / Idle
        let s1 = HudControlState::from_session(
            &PillState::Ready,
            false,
            None,
            None,
            &list,
            "Ask DeskDive…",
            false,
        );
        assert!(matches!(s1, HudControlState::LauncherIdle { .. }));

        // State 02: Active
        let s2 = HudControlState::from_session(
            &PillState::Running,
            false,
            Some("Clicking \"Project settings\"…"),
            Some("Opened Settings"),
            &list,
            "",
            false,
        );
        assert_eq!(
            s2,
            HudControlState::Active {
                action_readout: "Clicking \"Project settings\"…".into(),
                last_completed: Some("Opened Settings".into()),
            }
        );

        // State 03: Paused / User in Control
        let s3 = HudControlState::from_session(
            &PillState::Paused,
            true,
            Some("Clicking \"Project settings\"…"),
            None,
            &list,
            "",
            false,
        );
        assert_eq!(s3, HudControlState::PausedUserControl);

        // State 04: Confirm Gate
        let prompt = ReviewPrompt {
            review_id: 7,
            presentation_id: 11,
            details: Arc::new(ReviewDetails {
                action: ReviewAction::Click {
                    button: MouseButton::Left,
                    count: 1,
                },
                target: Some("Click \"Delete API key\" in Project settings".into()),
                application: Some("Safari".into()),
                display: None,
                effect: None,
            }),
            deadline: Instant::now(),
        };
        let s4 = HudControlState::from_session(
            &PillState::Reviewing(prompt),
            false,
            None,
            None,
            &list,
            "",
            false,
        );
        assert_eq!(
            s4,
            HudControlState::ConfirmGate {
                app_name: Some("Safari".into()),
                action_summary: "Click \"Delete API key\" in Project settings".into(),
            }
        );

        // State 05: Expanded Drawer + Task Queue (no mini-preview)
        let s5 = HudControlState::from_session(
            &PillState::Running,
            true,
            Some("Clicking \"Project settings\"…"),
            Some("Opened Settings"),
            &list,
            "",
            false,
        );
        assert_eq!(
            s5,
            HudControlState::ExpandedDrawer {
                action_readout: "Clicking \"Project settings\"…".into(),
                last_completed: Some("Opened Settings".into()),
                queue: vec![queued],
            }
        );
    }

    #[test]
    fn mcp_hud_visibility_and_action_readout_formatting() {
        assert!(mcp_hud_should_be_visible(false, true, HudStyle::Pill));
        assert!(mcp_hud_should_be_visible(false, true, HudStyle::Companion));
        assert!(!mcp_hud_should_be_visible(true, true, HudStyle::Pill));
        assert!(!mcp_hud_should_be_visible(false, false, HudStyle::Pill));
        assert!(!mcp_hud_should_be_visible(false, true, HudStyle::TrayOnly));

        assert_eq!(
            format_action_readout(Some(HudPhase::Clicking), Some("Project settings")),
            "Clicking \"Project settings\"…"
        );
        assert_eq!(
            format_action_readout(Some(HudPhase::Typing), None),
            "Typing…"
        );

        let (phase, readout, tag) = mcp_action_readout(&Action::Click {
            target: crate::models::Target::Point(crate::desktop::NormPoint { x: 0.5, y: 0.5 }),
            button: MouseButton::Left,
            count: 1,
        });
        assert_eq!(phase, HudPhase::Clicking);
        assert_eq!(readout, "Clicking target…");
        assert_eq!(tag, "DeskDive · Clicking");
    }

    #[test]
    fn micro_tag_anchors_5px_below_box_and_flips_at_bottom_edge() {
        let workspace = Rect {
            x: 0,
            y: 0,
            width: 1440,
            height: 900,
        };
        let box_mid = Rect {
            x: 100,
            y: 400,
            width: 180,
            height: 36,
        };
        let tag = micro_tag_rect(box_mid, workspace, 110, 22, 1.0);
        assert_eq!(tag.x, 100);
        assert_eq!(tag.y, 441); // 400 + 36 + 5

        let box_bottom = Rect {
            x: 100,
            y: 860,
            width: 180,
            height: 36,
        };
        let flipped = micro_tag_rect(box_bottom, workspace, 110, 22, 1.0);
        assert_eq!(flipped.y, 833); // 860 - 5 - 22
    }

    #[test]
    fn pill_layout_hit_tests_phase1_controls() {
        use crate::desktop::InputSource;
        use crate::overlay::{OverlayEvent, PillLayout, Scene};

        let host = Rect {
            x: 0,
            y: 0,
            width: 1440,
            height: 900,
        };
        let scene = Scene {
            revision: 1,
            bounds: host,
            shapes: vec![],
            pill: PillState::Running,
        };
        let mut layout = PillLayout::new(&scene, host);
        let btn = |x: i32| Rect {
            x,
            y: 6,
            width: 24,
            height: 24,
        };
        layout.take_control = Some(btn(10));
        layout.pause_annotate = Some(btn(40));
        layout.drawer_toggle = Some(btn(70));
        layout.mic_toggle = Some(btn(100));

        let now = Instant::now();
        assert_eq!(
            layout.hit_test(&scene.pill, 16, 16, now, InputSource::Physical),
            Some(OverlayEvent::TakeControlClicked)
        );
        assert_eq!(
            layout.hit_test(&scene.pill, 46, 16, now, InputSource::Physical),
            Some(OverlayEvent::PauseAndAnnotateClicked)
        );
        assert_eq!(
            layout.hit_test(&scene.pill, 76, 16, now, InputSource::Physical),
            Some(OverlayEvent::ToggleDrawerClicked)
        );
        assert_eq!(
            layout.hit_test(&scene.pill, 106, 16, now, InputSource::Physical),
            Some(OverlayEvent::VoiceToggleClicked)
        );
    }

    #[test]
    fn idle_status_and_relative_age_formatting() {
        use std::time::Duration;
        assert_eq!(format_relative_age(Duration::from_secs(0)), "0s ago");
        assert_eq!(format_relative_age(Duration::from_secs(4)), "4s ago");
        assert_eq!(format_relative_age(Duration::from_secs(125)), "2m ago");
        assert_eq!(format_relative_age(Duration::from_secs(3700)), "1h ago");

        assert_eq!(format_idle_status(None, None), "Ready");
        assert_eq!(
            format_idle_status(Some("click"), Some(Duration::from_secs(4))),
            "Ready · Clicked 4s ago"
        );
        assert_eq!(
            format_idle_status(Some("observe"), Some(Duration::from_secs(125))),
            "Ready · Checked screen 2m ago"
        );
        assert_eq!(
            format_idle_status(Some("scroll"), None),
            "Ready · Scrolled"
        );
        assert_eq!(
            format_active_status_with_pin(Some("observe"), None),
            "Working · Looking at screen…"
        );

        assert_eq!(
            mcp_short_action_label("desktop_observe", &serde_json::json!({})),
            "observe"
        );
        assert_eq!(
            mcp_short_action_label("desktop_act", &serde_json::json!({"action": {"click": {}}})),
            "click"
        );
        assert_eq!(
            mcp_short_action_label(
                "desktop_act",
                &serde_json::json!({"action": {"key": {"chord": ["cmd", "k"]}}})
            ),
            "key cmd+k"
        );
    }
}
