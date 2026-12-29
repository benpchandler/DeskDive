//! Phase 2 DeskDive macOS Control HUD models:
//! - Pause & Annotate capture state, drag normalization, and { rect, note } payload
//! - Synchronized Agent On-Screen Notes store and viewport-clamped callout geometry
//! - Floating Teleprompter script loader, auto-scroll, speed, and font controls
//! - Voice toggle provider boundary

use std::collections::{HashMap, VecDeque};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::desktop::Rect;

/// Warm amber (#F59E0B) used for Pause & Annotate screen border, selection box,
/// corner handles, and You · Note callout.
pub const ANNOTATE_AMBER_RGB: (u8, u8, u8) = (0xF5, 0x9E, 0x0B);
/// Soft amber fill alpha (~8%) inside the Pause & Annotate selection box.
pub const ANNOTATE_TINT_ALPHA: u8 = 20;
/// Minimum selection rectangle width/height in physical pixels to be treated as a region.
pub const MIN_ANNOTATION_DIM_PX: u32 = 8;

/// Structured user annotation delivered to the active session / agent on "Send & Resume".
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AnnotationPayload {
    pub rect: Rect,
    pub note: String,
}

impl AnnotationPayload {
    /// Format the annotation payload into an unambiguous prompt/context message
    /// containing exact screen coordinates and the user's note.
    pub fn to_agent_message(&self) -> String {
        let r = self.rect;
        let note = self.note.trim();
        if note.is_empty() {
            format!(
                "[User annotation on screen region x={}, y={}, width={}, height={}]",
                r.x, r.y, r.width, r.height
            )
        } else {
            format!(
                "[User annotation on screen region x={}, y={}, width={}, height={}]: {}",
                r.x, r.y, r.width, r.height, note
            )
        }
    }
}

/// Interactive state machine for Pause & Annotate mode (deskdive-pause-annotate.png).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum PauseAnnotateSession {
    #[default]
    Inactive,
    /// Annotation mode is active (warm-amber screen-edge border visible), waiting for drag.
    Armed,
    /// User is actively dragging an amber selection rectangle.
    Selecting {
        anchor: (i32, i32),
        current: (i32, i32),
    },
    /// User finished selecting a region and is editing the anchored "You · Note" bubble.
    Composing { rect: Rect, note: String },
}

impl PauseAnnotateSession {
    pub fn is_active(&self) -> bool {
        !matches!(self, Self::Inactive)
    }

    pub fn enter(&mut self) {
        *self = Self::Armed;
    }

    pub fn begin_drag(&mut self, x: i32, y: i32) {
        if self.is_active() {
            *self = Self::Selecting {
                anchor: (x, y),
                current: (x, y),
            };
        }
    }

    pub fn update_drag(&mut self, x: i32, y: i32) {
        if let Self::Selecting { current, .. } = self {
            *current = (x, y);
        }
    }

    /// Normalize the dragged rectangle (handling drags in any quadrant) and clamp
    /// it inside workspace bounds. Returns the finalized Rect if it meets minimum size.
    pub fn finish_drag(&mut self, workspace: Rect) -> Option<Rect> {
        let Self::Selecting { anchor, current } = *self else {
            return None;
        };
        let rect = normalize_and_clamp_rect(anchor, current, workspace);
        if rect.width < MIN_ANNOTATION_DIM_PX || rect.height < MIN_ANNOTATION_DIM_PX {
            *self = Self::Armed;
            return None;
        }
        *self = Self::Composing {
            rect,
            note: String::new(),
        };
        Some(rect)
    }

    pub fn current_selection(&self, workspace: Rect) -> Option<Rect> {
        match self {
            Self::Selecting { anchor, current } => {
                let r = normalize_and_clamp_rect(*anchor, *current, workspace);
                (r.width > 0 && r.height > 0).then_some(r)
            }
            Self::Composing { rect, .. } => Some(*rect),
            Self::Inactive | Self::Armed => None,
        }
    }

    pub fn set_note(&mut self, text: impl Into<String>) {
        if let Self::Composing { note, .. } = self {
            *note = text.into();
        }
    }

    pub fn push_char(&mut self, ch: char) {
        if let Self::Composing { note, .. } = self {
            note.push(ch);
        }
    }

    pub fn pop_char(&mut self) {
        if let Self::Composing { note, .. } = self {
            note.pop();
        }
    }

    /// Clear the current selection and note while staying in Pause & Annotate mode.
    pub fn clear_selection(&mut self) {
        if self.is_active() {
            *self = Self::Armed;
        }
    }

    /// Build the final { rect, note } payload for "Send & Resume" and reset to Inactive.
    pub fn take_payload(&mut self) -> Option<AnnotationPayload> {
        let Self::Composing { rect, note } = std::mem::take(self) else {
            return None;
        };
        Some(AnnotationPayload {
            rect,
            note: note.trim().to_owned(),
        })
    }

    /// Exit Pause & Annotate mode without resuming automation (Cancel / Esc).
    pub fn cancel(&mut self) {
        *self = Self::Inactive;
    }
}

/// Normalize two drag endpoints in any direction and clamp strictly inside workspace.
pub fn normalize_and_clamp_rect(a: (i32, i32), b: (i32, i32), workspace: Rect) -> Rect {
    let ws_right = workspace.x.saturating_add_unsigned(workspace.width);
    let ws_bottom = workspace.y.saturating_add_unsigned(workspace.height);
    let x1 = a.0.min(b.0).clamp(workspace.x, ws_right);
    let y1 = a.1.min(b.1).clamp(workspace.y, ws_bottom);
    let x2 = a.0.max(b.0).clamp(workspace.x, ws_right);
    let y2 = a.1.max(b.1).clamp(workspace.y, ws_bottom);
    Rect {
        x: x1,
        y: y1,
        width: x1.abs_diff(x2),
        height: y1.abs_diff(y2),
    }
}

/// Compute viewport-clamped placement for a callout card (used by both the
/// Pause & Annotate "You · Note" bubble and Synchronized Agent Note card).
pub fn clamped_callout_rect(
    anchor: Option<Rect>,
    workspace: Rect,
    card_width: u32,
    card_height: u32,
    scale: f32,
) -> Rect {
    let margin = (16.0 * scale.max(1.0)).round() as i32;
    let gap = (18.0 * scale.max(1.0)).round() as i32;
    let w = card_width.min(workspace.width);
    let h = card_height.min(workspace.height);
    let min_x = workspace.x.saturating_add(margin).min(
        workspace
            .x
            .saturating_add_unsigned(workspace.width.saturating_sub(w)),
    );
    let max_x = workspace
        .x
        .saturating_add_unsigned(workspace.width.saturating_sub(w))
        .saturating_sub(margin)
        .max(min_x);
    let min_y = workspace.y.saturating_add(margin).min(
        workspace
            .y
            .saturating_add_unsigned(workspace.height.saturating_sub(h)),
    );
    let max_y = workspace
        .y
        .saturating_add_unsigned(workspace.height.saturating_sub(h))
        .saturating_sub(margin)
        .max(min_y);

    let Some(target) = anchor else {
        // Default bottom-left floating position clear of top-right HUD pill and bottom-right teleprompter.
        return Rect {
            x: min_x,
            y: max_y,
            width: w,
            height: h,
        };
    };

    let below_y = target
        .y
        .saturating_add_unsigned(target.height)
        .saturating_add(gap);
    let y = if below_y <= max_y {
        below_y
    } else {
        target
            .y
            .saturating_sub(gap)
            .saturating_sub_unsigned(h)
            .clamp(min_y, max_y)
    };
    let x = target.x.clamp(min_x, max_x);
    Rect {
        x,
        y,
        width: w,
        height: h,
    }
}

/// Which side of its anchor a Synchronized Agent Note card was placed on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AgentNoteSide {
    Right,
    Left,
    Below,
    Above,
    /// No anchor: default floating position.
    Floating,
}

/// Gap between an anchor and its Agent Note card, in points.
pub const AGENT_NOTE_GAP_PT: f32 = 24.0;
/// Minimum clearance above/below an anchor so the card clears the target micro-tag.
pub const AGENT_NOTE_VERTICAL_CLEARANCE_PT: f32 = 44.0;

/// True when two rectangles share any area.
pub fn rects_overlap(a: Rect, b: Rect) -> bool {
    let (ar, ab) = (
        i64::from(a.x) + i64::from(a.width),
        i64::from(a.y) + i64::from(a.height),
    );
    let (br, bb) = (
        i64::from(b.x) + i64::from(b.width),
        i64::from(b.y) + i64::from(b.height),
    );
    i64::from(a.x) < br && i64::from(b.x) < ar && i64::from(a.y) < bb && i64::from(b.y) < ab
}

/// Place a Synchronized Agent Note card beside its anchor without covering the
/// anchor or the target micro-tag under it (deskdive-live-notes-teleprompter.png):
/// 1. to the RIGHT of the anchor, top-aligned;
/// 2. otherwise to the LEFT of the anchor, top-aligned;
/// 3. otherwise BELOW the anchor with >= 44pt clearance, or ABOVE it when near the bottom.
///
/// `avoid` lists other on-screen marks (e.g. annotation label pills) the card should not cover.
/// All coordinates are workspace-local physical pixels.
pub fn agent_note_rect(
    anchor: Option<Rect>,
    workspace: Rect,
    card_width: u32,
    card_height: u32,
    scale: f32,
    avoid: &[Rect],
) -> (Rect, AgentNoteSide) {
    let Some(target) = anchor else {
        let card = clamped_callout_rect(None, workspace, card_width, card_height, scale);
        return (card, AgentNoteSide::Floating);
    };
    let s = scale.max(1.0);
    let margin = (16.0 * s).round() as i32;
    let gap = (AGENT_NOTE_GAP_PT * s).round() as i32;
    let clearance = (AGENT_NOTE_VERTICAL_CLEARANCE_PT * s).round() as i32;
    let w = card_width.min(workspace.width);
    let h = card_height.min(workspace.height);
    let ws_right = workspace.x + workspace.width as i32;
    let ws_bottom = workspace.y + workspace.height as i32;
    let min_x = (workspace.x + margin).min(ws_right - w as i32);
    let max_x = (ws_right - w as i32 - margin).max(min_x);
    let min_y = (workspace.y + margin).min(ws_bottom - h as i32);
    let max_y = (ws_bottom - h as i32 - margin).max(min_y);

    let t_right = target.x + target.width as i32;
    let t_bottom = target.y + target.height as i32;
    let micro_tag = crate::overlay::hud_control::micro_tag_rect(
        target,
        workspace,
        (140.0 * s).round() as u32,
        (24.0 * s).round() as u32,
        scale,
    );
    let hard: Vec<Rect> = vec![target, micro_tag];
    let clear_hard = |r: &Rect| !hard.iter().any(|o| rects_overlap(*r, *o));
    let clear_all = |r: &Rect| clear_hard(r) && !avoid.iter().any(|o| rects_overlap(*r, *o));
    let rect = |x: i32, y: i32| Rect {
        x,
        y,
        width: w,
        height: h,
    };
    let nudge = (gap / 2).max(1);

    // Side candidates: top-aligned with the anchor, nudged vertically past a label pill if needed.
    let side_ys = |x: i32| -> Vec<i32> {
        let mut ys = vec![target.y.clamp(min_y, max_y)];
        for o in avoid {
            if o.x < x + w as i32 && x < o.x + o.width as i32 {
                ys.push((o.y - nudge - h as i32).clamp(min_y, max_y));
                ys.push((o.y + o.height as i32 + nudge).clamp(min_y, max_y));
            }
        }
        ys
    };

    let right_x = t_right + gap;
    if right_x <= max_x {
        for y in side_ys(right_x) {
            let c = rect(right_x, y);
            if clear_all(&c) {
                return (c, AgentNoteSide::Right);
            }
        }
    }
    let left_x = target.x - gap - w as i32;
    if left_x >= min_x {
        for y in side_ys(left_x) {
            let c = rect(left_x, y);
            if clear_all(&c) {
                return (c, AgentNoteSide::Left);
            }
        }
    }
    let x = target.x.clamp(min_x, max_x);
    let below_y = t_bottom + clearance;
    let above_y = target.y - clearance - h as i32;
    let near_bottom = below_y + h as i32 > max_y + margin;
    let order = if near_bottom {
        [
            (above_y, AgentNoteSide::Above),
            (below_y, AgentNoteSide::Below),
        ]
    } else {
        [
            (below_y, AgentNoteSide::Below),
            (above_y, AgentNoteSide::Above),
        ]
    };
    for pass_all in [true, false] {
        for (y, side) in order {
            let fits = match side {
                AgentNoteSide::Below => y + h as i32 <= ws_bottom,
                _ => y >= workspace.y,
            };
            if !fits {
                continue;
            }
            let mut ys = vec![y];
            for o in avoid {
                ys.push(match side {
                    AgentNoteSide::Below => o.y + o.height as i32 + nudge,
                    _ => o.y - nudge - h as i32,
                });
            }
            for yy in ys {
                if yy < workspace.y || yy + h as i32 > ws_bottom {
                    continue;
                }
                let c = rect(x, yy);
                if clear_hard(&c) && (!pass_all || !avoid.iter().any(|o| rects_overlap(c, *o))) {
                    return (c, side);
                }
            }
        }
        // Sides that were blocked only by a label pill are still better than covering the anchor.
        if pass_all {
            if right_x <= max_x {
                let c = rect(right_x, target.y.clamp(min_y, max_y));
                if clear_hard(&c) {
                    return (c, AgentNoteSide::Right);
                }
            }
            if left_x >= min_x {
                let c = rect(left_x, target.y.clamp(min_y, max_y));
                if clear_hard(&c) {
                    return (c, AgentNoteSide::Left);
                }
            }
        }
    }
    // Last resort (workspace too small for any clean slot): least total overlap.
    let obstacles: Vec<Rect> = hard.iter().chain(avoid.iter()).copied().collect();
    let candidates = [
        (
            rect(right_x.min(max_x), target.y.clamp(min_y, max_y)),
            AgentNoteSide::Right,
        ),
        (
            rect(left_x.max(min_x), target.y.clamp(min_y, max_y)),
            AgentNoteSide::Left,
        ),
        (rect(x, below_y.clamp(min_y, max_y)), AgentNoteSide::Below),
        (rect(x, above_y.clamp(min_y, max_y)), AgentNoteSide::Above),
    ];
    let mut best = candidates[2];
    let mut best_cost = i64::MAX;
    for (c, side) in candidates {
        let cost: i64 = obstacles
            .iter()
            .map(|o| {
                let ix = (c.x + c.width as i32).min(o.x + o.width as i32) - c.x.max(o.x);
                let iy = (c.y + c.height as i32).min(o.y + o.height as i32) - c.y.max(o.y);
                i64::from(ix.max(0)) * i64::from(iy.max(0))
            })
            .sum();
        if cost < best_cost {
            best_cost = cost;
            best = (c, side);
        }
    }
    best
}

/// Orthogonal leader line from the nearest edge of `anchor` to the nearest edge
/// of `card`, as a polyline that stays in the gap between them. Empty when the
/// card floats unanchored or the geometry leaves no gap.
pub fn agent_note_leader(anchor: Rect, card: Rect, side: AgentNoteSide) -> Vec<(f32, f32)> {
    let a_l = anchor.x as f32;
    let a_r = (anchor.x + anchor.width as i32) as f32;
    let a_t = anchor.y as f32;
    let a_b = (anchor.y + anchor.height as i32) as f32;
    let c_l = card.x as f32;
    let c_r = (card.x + card.width as i32) as f32;
    let c_t = card.y as f32;
    let c_b = (card.y + card.height as i32) as f32;
    let a_cy = (a_t + a_b) * 0.5;
    let c_cy = (c_t + c_b) * 0.5;
    let a_cx = (a_l + a_r) * 0.5;
    let c_cx = (c_l + c_r) * 0.5;
    match side {
        AgentNoteSide::Right if c_l >= a_r => {
            let mid = (a_r + c_l) * 0.5;
            vec![(a_r, a_cy), (mid, a_cy), (mid, c_cy), (c_l, c_cy)]
        }
        AgentNoteSide::Left if c_r <= a_l => {
            let mid = (c_r + a_l) * 0.5;
            vec![(a_l, a_cy), (mid, a_cy), (mid, c_cy), (c_r, c_cy)]
        }
        AgentNoteSide::Below if c_t >= a_b => {
            let mid = (a_b + c_t) * 0.5;
            vec![(a_cx, a_b), (a_cx, mid), (c_cx, mid), (c_cx, c_t)]
        }
        AgentNoteSide::Above if c_b <= a_t => {
            let mid = (c_b + a_t) * 0.5;
            vec![(a_cx, a_t), (a_cx, mid), (c_cx, mid), (c_cx, c_b)]
        }
        _ => Vec::new(),
    }
}

/// Synchronized Agent On-Screen Note (deskdive-live-notes-teleprompter.png).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentNote {
    pub id: u64,
    pub step_label: Option<String>,
    pub body: String,
    pub anchor: Option<Rect>,
}

/// Lifecycle manager for the currently visible Synchronized Agent On-Screen Note.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AgentNoteStore {
    next_id: u64,
    active: Option<AgentNote>,
}

impl AgentNoteStore {
    pub fn new() -> Self {
        Self {
            next_id: 1,
            active: None,
        }
    }

    /// Post or replace the active synchronized agent on-screen note.
    /// Rejects empty/whitespace-only bodies.
    pub fn post(
        &mut self,
        step_label: Option<String>,
        body: impl Into<String>,
        anchor: Option<Rect>,
    ) -> Option<AgentNote> {
        let body = body.into().trim().to_owned();
        if body.is_empty() {
            return None;
        }
        let step_label = step_label
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
        if self.next_id == 0 {
            self.next_id = 1;
        }
        let note = AgentNote {
            id: self.next_id,
            step_label,
            body,
            anchor,
        };
        self.next_id = self.next_id.saturating_add(1);
        self.active = Some(note.clone());
        Some(note)
    }

    /// Update the active note in place (keeping its ID if one is active, otherwise posting new).
    pub fn update(
        &mut self,
        step_label: Option<String>,
        body: impl Into<String>,
        anchor: Option<Rect>,
    ) -> Option<AgentNote> {
        let body = body.into().trim().to_owned();
        if body.is_empty() {
            return None;
        }
        let step_label = step_label
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
        if let Some(existing) = &mut self.active {
            existing.step_label = step_label;
            existing.body = body;
            existing.anchor = anchor;
            Some(existing.clone())
        } else {
            self.post(step_label, body, anchor)
        }
    }

    /// Dismiss the active note.
    pub fn dismiss(&mut self) -> Option<AgentNote> {
        self.active.take()
    }

    pub fn active(&self) -> Option<&AgentNote> {
        self.active.as_ref()
    }
}

/// Window-level attention outline ("Needs you in this app") drawn around a target
/// window's backing-pixel bounds on the capture-excluded HUD canvas.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowAttention {
    pub bounds: Rect,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
}

impl WindowAttention {
    pub fn badge_text(&self) -> String {
        if let Some(label) = self
            .label
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return label.to_owned();
        }
        match self.app.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            Some(app) => format!("Needs you in {app}"),
            None => "Needs your attention".into(),
        }
    }
}

/// Visual tone for a dismissible on-screen message bubble.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BubbleTone {
    #[default]
    Info,
    Attention,
    Urgent,
}

/// Delivery readiness of the agent owning an on-screen message bubble.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BubbleAgentStatus {
    /// Agent is actively blocked in `wait_reply` — user reply wakes it immediately.
    Waiting,
    /// Agent is connected / mid-run — user reply piggybacks onto its next DeskDive call.
    #[default]
    Active,
    /// Agent ended its turn or disconnected — reply queues, copies to clipboard, and offers "Open <App>".
    Idle,
}

/// One user reply submitted from a floating message bubble, routed back exclusively
/// to the bubble's originating `owner_id`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BubbleReply {
    pub bubble_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_label: Option<String>,
    pub text: String,
    /// Unix epoch milliseconds when the reply was submitted.
    pub sent_at_ms: u64,
    /// Delivery path taken: `"delivered_live"`, `"queued"`, or `"idle"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery: Option<String>,
}

/// Structured push parameters for multi-agent replyable bubbles.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BubblePushSpec {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    pub body: String,
    #[serde(default)]
    pub tone: BubbleTone,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_label: Option<String>,
    #[serde(default)]
    pub status: BubbleAgentStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_app_pid: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_app_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_hook: Option<String>,
}

/// One floating, click-to-dismiss, replyable on-screen message bubble.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessageBubble {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    pub body: String,
    #[serde(default)]
    pub tone: BubbleTone,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_label: Option<String>,
    #[serde(default)]
    pub status: BubbleAgentStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_app_pid: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_app_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_reply: Option<String>,
}

pub const MAX_MESSAGE_BUBBLES: usize = 5;
const MAX_PENDING_REPLIES_PER_OWNER: usize = 64;
const MAX_REMEMBERED_OWNERS: usize = 64;

#[derive(Clone, Debug)]
struct BubbleOwnerMeta {
    owner_id: Option<String>,
    agent_label: Option<String>,
    status: BubbleAgentStatus,
}

fn epoch_millis_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Bounded FIFO store of active on-screen message bubbles with multi-agent ownership
/// isolation and deterministic reply routing back to the originating agent.
#[derive(Clone, Debug, Default)]
pub struct MessageBubbleStore {
    next_id: u64,
    bubbles: Vec<MessageBubble>,
    recent_owners: HashMap<String, BubbleOwnerMeta>,
    recent_order: VecDeque<String>,
    pending_replies: HashMap<String, Vec<BubbleReply>>,
    owner_hooks: HashMap<String, String>,
}

impl MessageBubbleStore {
    pub fn new() -> Self {
        Self::default()
    }

    fn alloc_id(&mut self, base: Option<&str>) -> String {
        loop {
            self.next_id += 1;
            let candidate = match base {
                Some(prefix) => format!("{prefix}-{}", self.next_id),
                None => format!("bubble-{}", self.next_id),
            };
            if !self.bubbles.iter().any(|b| b.id == candidate) {
                return candidate;
            }
        }
    }

    fn remember_owner(&mut self, bubble: &MessageBubble) {
        if !self.recent_owners.contains_key(&bubble.id) {
            self.recent_order.push_back(bubble.id.clone());
            while self.recent_order.len() > MAX_REMEMBERED_OWNERS {
                if let Some(oldest) = self.recent_order.pop_front() {
                    self.recent_owners.remove(&oldest);
                }
            }
        }
        self.recent_owners.insert(
            bubble.id.clone(),
            BubbleOwnerMeta {
                owner_id: bubble.owner_id.clone(),
                agent_label: bubble.agent_label.clone(),
                status: bubble.status,
            },
        );
    }

    pub fn push(
        &mut self,
        id: Option<String>,
        title: Option<String>,
        body: impl Into<String>,
        tone: BubbleTone,
    ) -> Option<MessageBubble> {
        self.push_owned(BubblePushSpec {
            id,
            title,
            body: body.into(),
            tone,
            ..Default::default()
        })
    }

    pub fn push_owned(&mut self, spec: BubblePushSpec) -> Option<MessageBubble> {
        let body = spec.body.trim().to_owned();
        if body.is_empty() {
            return None;
        }
        let title = spec
            .title
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
        let owner_id = spec
            .owner_id
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
        let agent_label = spec
            .agent_label
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
        let parent_app_name = spec
            .parent_app_name
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
        if let (Some(owner), Some(hook)) = (
            owner_id.as_ref(),
            spec.reply_hook
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty()),
        ) {
            self.owner_hooks.insert(owner.clone(), hook.to_owned());
        }

        let requested_id = spec
            .id
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());

        // Prevent cross-agent ID collisions: if Agent B supplies an explicit ID already owned
        // by Agent A, disambiguate it rather than overwriting Agent A's card.
        let id = match requested_id {
            Some(req_id) => {
                let conflict = self.bubbles.iter().any(|b| {
                    b.id == req_id
                        && b.owner_id.is_some()
                        && owner_id.is_some()
                        && b.owner_id != owner_id
                });
                if conflict {
                    self.alloc_id(Some(&req_id))
                } else {
                    req_id
                }
            }
            None => self.alloc_id(None),
        };

        let existing_last_reply = self
            .bubbles
            .iter()
            .find(|b| b.id == id && b.owner_id == owner_id)
            .and_then(|b| b.last_reply.clone());

        let bubble = MessageBubble {
            id: id.clone(),
            title,
            body,
            tone: spec.tone,
            owner_id,
            agent_label,
            status: spec.status,
            parent_app_pid: spec.parent_app_pid,
            parent_app_name,
            last_reply: existing_last_reply,
        };
        if let Some(pos) = self.bubbles.iter().position(|b| b.id == id) {
            self.bubbles[pos] = bubble.clone();
        } else {
            self.bubbles.push(bubble.clone());
            while self.bubbles.len() > MAX_MESSAGE_BUBBLES {
                self.bubbles.remove(0);
            }
        }
        self.remember_owner(&bubble);
        Some(bubble)
    }

    pub fn dismiss(&mut self, id: Option<&str>) -> usize {
        self.dismiss_owned(id, None).unwrap_or(0)
    }

    /// Dismiss one bubble or clear all bubbles, enforcing `owner_id` isolation when called by
    /// an agent (`owner_id = Some(...)`). Local user HUD clicks pass `owner_id = None`.
    pub fn dismiss_owned(
        &mut self,
        id: Option<&str>,
        owner_id: Option<&str>,
    ) -> Result<usize, String> {
        let owner = owner_id.map(str::trim).filter(|s| !s.is_empty());
        match id.map(str::trim).filter(|s| !s.is_empty()) {
            Some(target) => {
                if let Some(caller) = owner
                    && let Some(existing) = self.bubbles.iter().find(|b| b.id == target)
                    && let Some(bubble_owner) = existing.owner_id.as_deref()
                    && bubble_owner != caller
                {
                    return Err(format!("Bubble '{target}' is owned by another agent"));
                }
                let before = self.bubbles.len();
                self.bubbles.retain(|b| b.id != target);
                Ok(before - self.bubbles.len())
            }
            None => {
                let before = self.bubbles.len();
                match owner {
                    Some(caller) => self
                        .bubbles
                        .retain(|b| b.owner_id.as_deref() != Some(caller)),
                    None => self.bubbles.clear(),
                }
                Ok(before - self.bubbles.len())
            }
        }
    }

    /// Verify that `owner_id` is allowed to wait on / read replies for `bubble_id`.
    pub fn verify_owner(&self, bubble_id: &str, owner_id: &str) -> Result<(), String> {
        let target = bubble_id.trim();
        let caller = owner_id.trim();
        if let Some(existing) = self.bubbles.iter().find(|b| b.id == target) {
            if let Some(bubble_owner) = existing.owner_id.as_deref()
                && bubble_owner != caller
            {
                return Err(format!("Bubble '{target}' is owned by another agent"));
            }
            return Ok(());
        }
        if let Some(meta) = self.recent_owners.get(target) {
            if let Some(bubble_owner) = meta.owner_id.as_deref()
                && bubble_owner != caller
            {
                return Err(format!("Bubble '{target}' is owned by another agent"));
            }
            return Ok(());
        }
        Err(format!("Unknown bubble '{target}'"))
    }

    pub fn set_bubble_status(
        &mut self,
        bubble_id: &str,
        owner_id: Option<&str>,
        status: BubbleAgentStatus,
    ) -> bool {
        let target = bubble_id.trim();
        let caller = owner_id.map(str::trim).filter(|s| !s.is_empty());
        let mut changed = false;
        for b in &mut self.bubbles {
            if b.id == target
                && (caller.is_none() || b.owner_id.is_none() || b.owner_id.as_deref() == caller)
                && b.status != status
            {
                b.status = status;
                changed = true;
            }
        }
        if let Some(meta) = self.recent_owners.get_mut(target)
            && (caller.is_none() || meta.owner_id.is_none() || meta.owner_id.as_deref() == caller)
        {
            meta.status = status;
        }
        changed
    }

    pub fn set_owner_status(&mut self, owner_id: &str, status: BubbleAgentStatus) -> bool {
        let caller = owner_id.trim();
        if caller.is_empty() {
            return false;
        }
        let mut changed = false;
        for b in &mut self.bubbles {
            if b.owner_id.as_deref() == Some(caller) && b.status != status {
                b.status = status;
                changed = true;
            }
        }
        for meta in self.recent_owners.values_mut() {
            if meta.owner_id.as_deref() == Some(caller) {
                meta.status = status;
            }
        }
        changed
    }

    /// Record a user reply for `bubble_id`. Routes exclusively to the bubble's originating
    /// `owner_id`. When `delivered_live` is false (no blocked `wait_reply` waiter), buffers
    /// the reply in `pending_replies[owner_id]` for the agent's next tool call / `take_replies`.
    /// Returns `(reply, optional_reply_hook_for_owner)`.
    pub fn submit_reply(
        &mut self,
        bubble_id: &str,
        text: &str,
        delivered_live: bool,
    ) -> Option<(BubbleReply, Option<String>)> {
        let target = bubble_id.trim();
        let trimmed = text.trim();
        if target.is_empty() || trimmed.is_empty() {
            return None;
        }
        let meta = if let Some(b) = self.bubbles.iter_mut().find(|b| b.id == target) {
            b.last_reply = Some(trimmed.to_owned());
            BubbleOwnerMeta {
                owner_id: b.owner_id.clone(),
                agent_label: b.agent_label.clone(),
                status: b.status,
            }
        } else {
            self.recent_owners.get(target)?.clone()
        };

        let delivery = if delivered_live {
            "delivered_live"
        } else if meta.status == BubbleAgentStatus::Idle {
            "idle"
        } else {
            "queued"
        };

        let reply = BubbleReply {
            bubble_id: target.to_owned(),
            owner_id: meta.owner_id.clone(),
            agent_label: meta.agent_label,
            text: trimmed.to_owned(),
            sent_at_ms: epoch_millis_now(),
            delivery: Some(delivery.to_owned()),
        };

        let hook = meta
            .owner_id
            .as_deref()
            .and_then(|o| self.owner_hooks.get(o).cloned());

        if !delivered_live {
            let key = meta
                .owner_id
                .clone()
                .unwrap_or_else(|| "__unowned__".to_owned());
            let queue = self.pending_replies.entry(key).or_default();
            queue.push(reply.clone());
            while queue.len() > MAX_PENDING_REPLIES_PER_OWNER {
                queue.remove(0);
            }
        }
        Some((reply, hook))
    }

    /// Drain pending replies addressed to `owner_id`, optionally filtered to one `bubble_id`.
    pub fn take_replies(&mut self, owner_id: &str, bubble_id: Option<&str>) -> Vec<BubbleReply> {
        let key = owner_id.trim();
        if key.is_empty() {
            return Vec::new();
        }
        let filter = bubble_id.map(str::trim).filter(|s| !s.is_empty());
        let Some(queue) = self.pending_replies.get_mut(key) else {
            return Vec::new();
        };
        let taken = match filter {
            Some(target) => {
                let mut matched = Vec::new();
                let mut remaining = Vec::new();
                for r in queue.drain(..) {
                    if r.bubble_id == target {
                        matched.push(r);
                    } else {
                        remaining.push(r);
                    }
                }
                *queue = remaining;
                matched
            }
            None => std::mem::take(queue),
        };
        if queue.is_empty() {
            self.pending_replies.remove(key);
        }
        taken
    }

    pub fn list(&self) -> Vec<MessageBubble> {
        self.bubbles.clone()
    }
}

/// Teleprompter configuration bounds.
pub const TELEPROMPTER_MIN_SPEED: f32 = 0.5;
pub const TELEPROMPTER_MAX_SPEED: f32 = 2.5;
pub const TELEPROMPTER_SPEED_STEP: f32 = 0.25;
pub const TELEPROMPTER_MIN_FONT_PT: f32 = 12.0;
pub const TELEPROMPTER_MAX_FONT_PT: f32 = 28.0;
pub const TELEPROMPTER_FONT_STEP_PT: f32 = 2.0;
pub const TELEPROMPTER_BASE_PX_PER_SEC: f32 = 28.0;

/// Floating Teleprompter panel state (deskdive-live-notes-teleprompter.png).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TeleprompterState {
    pub visible: bool,
    pub source_name: String,
    pub lines: Vec<String>,
    pub active_line: usize,
    pub scroll_offset_px: f32,
    pub playing: bool,
    pub speed: f32,
    pub font_size_pt: f32,
    pub excluded_from_capture: bool,
}

impl Default for TeleprompterState {
    fn default() -> Self {
        Self {
            visible: false,
            source_name: "notes.md".into(),
            lines: Vec::new(),
            active_line: 0,
            scroll_offset_px: 0.0,
            playing: false,
            speed: 1.0,
            font_size_pt: 15.0,
            excluded_from_capture: true,
        }
    }
}

impl TeleprompterState {
    pub fn new() -> Self {
        Self::default()
    }

    /// Load inline text/notes into the teleprompter and make it visible.
    pub fn load_text(&mut self, title: impl Into<String>, content: &str) {
        let title = title.into().trim().to_owned();
        self.source_name = if title.is_empty() {
            "notes.md".into()
        } else {
            title
        };
        self.lines = content
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(ToOwned::to_owned)
            .collect();
        self.active_line = 0;
        self.scroll_offset_px = 0.0;
        self.playing = false;
        self.visible = true;
    }

    /// Load a script or notes file from disk into the teleprompter.
    pub fn load_file(&mut self, path: &Path) -> std::io::Result<()> {
        let content = std::fs::read_to_string(path)?;
        let name = path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("script.md");
        self.load_text(name, &content);
        Ok(())
    }

    pub fn full_text(&self) -> String {
        self.lines.join("\n\n")
    }

    pub fn toggle_play(&mut self) -> bool {
        if self.lines.is_empty() {
            self.playing = false;
        } else {
            self.playing = !self.playing;
        }
        self.playing
    }

    pub fn set_speed(&mut self, speed: f32) {
        if speed.is_finite() {
            self.speed = speed.clamp(TELEPROMPTER_MIN_SPEED, TELEPROMPTER_MAX_SPEED);
        }
    }

    pub fn speed_up(&mut self) -> f32 {
        self.set_speed(self.speed + TELEPROMPTER_SPEED_STEP);
        self.speed
    }

    pub fn speed_down(&mut self) -> f32 {
        self.set_speed(self.speed - TELEPROMPTER_SPEED_STEP);
        self.speed
    }

    pub fn set_font_size(&mut self, pt: f32) {
        if pt.is_finite() {
            self.font_size_pt = pt.clamp(TELEPROMPTER_MIN_FONT_PT, TELEPROMPTER_MAX_FONT_PT);
        }
    }

    pub fn font_up(&mut self) -> f32 {
        self.set_font_size(self.font_size_pt + TELEPROMPTER_FONT_STEP_PT);
        self.font_size_pt
    }

    pub fn font_down(&mut self) -> f32 {
        self.set_font_size(self.font_size_pt - TELEPROMPTER_FONT_STEP_PT);
        self.font_size_pt
    }

    pub fn show(&mut self) {
        self.visible = true;
    }

    pub fn hide(&mut self) {
        self.visible = false;
        self.playing = false;
    }

    /// Advance auto-scroll by dt_secs while playing. Updates active_line based on
    /// estimated line height and pauses automatically at the end of the script.
    pub fn advance_scroll(&mut self, dt_secs: f32) {
        if !self.playing || !dt_secs.is_finite() || dt_secs <= 0.0 || self.lines.is_empty() {
            return;
        }
        let line_height_px = self.font_size_pt * 2.2;
        let max_scroll = ((self.lines.len().saturating_sub(1)) as f32) * line_height_px;
        let delta = TELEPROMPTER_BASE_PX_PER_SEC * self.speed * dt_secs;
        self.scroll_offset_px = (self.scroll_offset_px + delta).min(max_scroll);
        self.active_line = ((self.scroll_offset_px / line_height_px).floor() as usize)
            .min(self.lines.len().saturating_sub(1));
        if self.scroll_offset_px >= max_scroll {
            self.playing = false;
        }
    }
}

/// Result of toggling voice input from the HUD mic button.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VoiceToggleOutcome {
    /// Connected to DeskDive's active speech/audio backend; bool is the new muted state.
    ActiveMuted(bool),
    /// No live STT/speech provider is configured for this session (pluggable boundary).
    ProviderUnavailable,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pause_annotate_drag_normalize_clamp_and_payload() {
        let ws = Rect {
            x: 0,
            y: 0,
            width: 1440,
            height: 900,
        };
        let mut session = PauseAnnotateSession::default();
        assert!(!session.is_active());

        session.enter();
        assert!(session.is_active());

        // Drag bottom-right -> top-left extending outside workspace bounds
        session.begin_drag(420, 320);
        session.update_drag(-50, 120);
        let rect = session.finish_drag(ws).unwrap();
        assert_eq!(
            rect,
            Rect {
                x: 0,
                y: 120,
                width: 420,
                height: 200,
            }
        );

        session.set_note("  Rotate this Production key instead of Staging  ");
        let payload = session.take_payload().unwrap();
        assert_eq!(payload.rect, rect);
        assert_eq!(
            payload.note,
            "Rotate this Production key instead of Staging"
        );
        assert!(
            payload
                .to_agent_message()
                .contains("x=0, y=120, width=420, height=200")
        );
        assert!(!session.is_active());

        // Cancel preserves clean reset without payload
        session.enter();
        session.begin_drag(100, 100);
        session.update_drag(300, 220);
        assert!(session.finish_drag(ws).is_some());
        session.cancel();
        assert!(!session.is_active());
        assert_eq!(session.take_payload(), None);
    }

    #[test]
    fn pause_annotate_rejects_tiny_accidental_click() {
        let ws = Rect {
            x: 0,
            y: 0,
            width: 1440,
            height: 900,
        };
        let mut session = PauseAnnotateSession::default();
        session.enter();
        session.begin_drag(200, 200);
        session.update_drag(203, 204);
        assert_eq!(session.finish_drag(ws), None);
        assert_eq!(session, PauseAnnotateSession::Armed);
    }

    #[test]
    fn agent_note_lifecycle_and_viewport_clamping() {
        let ws = Rect {
            x: 0,
            y: 0,
            width: 1440,
            height: 900,
        };
        let mut store = AgentNoteStore::new();
        assert_eq!(store.post(None, "   ", None), None);

        let anchor = Rect {
            x: 1300,
            y: 820,
            width: 120,
            height: 40,
        };
        let posted = store
            .post(
                Some("Step 2 of 4".into()),
                "Opening Project settings to verify webhook signing secrets.",
                Some(anchor),
            )
            .unwrap();
        assert_eq!(posted.id, 1);
        assert_eq!(posted.step_label.as_deref(), Some("Step 2 of 4"));

        // Clamped callout never escapes workspace bounds even when anchored at bottom-right corner
        let card = clamped_callout_rect(posted.anchor, ws, 320, 110, 1.0);
        assert!(card.x >= ws.x);
        assert!(card.y >= ws.y);
        assert!(card.x + card.width as i32 <= ws.x + ws.width as i32);
        assert!(card.y + card.height as i32 <= ws.y + ws.height as i32);

        // Update keeps ID
        let updated = store
            .update(Some("Step 3 of 4".into()), "Rotating key now.", None)
            .unwrap();
        assert_eq!(updated.id, 1);
        assert_eq!(store.active().unwrap().body, "Rotating key now.");

        // Dismiss clears active note
        assert!(store.dismiss().is_some());
        assert!(store.active().is_none());
    }

    #[test]
    fn agent_note_never_overlaps_anchor_micro_tag_or_labels() {
        let tag_for = |a: Rect, ws: Rect, scale: f32| {
            crate::overlay::hud_control::micro_tag_rect(
                a,
                ws,
                (140.0 * scale.max(1.0)).round() as u32,
                (24.0 * scale.max(1.0)).round() as u32,
                scale,
            )
        };
        for scale in [1.0_f32, 2.0_f32] {
            let ws = Rect {
                x: 0,
                y: 0,
                width: (1440.0 * scale) as u32,
                height: (900.0 * scale) as u32,
            };
            let (cw, ch) = ((310.0 * scale) as u32, (92.0 * scale) as u32);
            let px = |v: f32| (v * scale) as i32;
            let cases = [
                // right-side placement
                (
                    Rect {
                        x: px(500.0),
                        y: px(320.0),
                        width: px(430.0) as u32,
                        height: px(180.0) as u32,
                    },
                    AgentNoteSide::Right,
                ),
                // left-edge flip: anchor hugs the right edge
                (
                    Rect {
                        x: px(1180.0),
                        y: px(300.0),
                        width: px(240.0) as u32,
                        height: px(160.0) as u32,
                    },
                    AgentNoteSide::Left,
                ),
            ];
            for (anchor, expected) in cases {
                let (card, side) = agent_note_rect(Some(anchor), ws, cw, ch, scale, &[]);
                assert_eq!(side, expected, "scale {scale} anchor {anchor:?}");
                assert!(!rects_overlap(card, anchor));
                assert!(!rects_overlap(card, tag_for(anchor, ws, scale)));
                assert!(card.x >= ws.x && card.y >= ws.y);
                assert!(card.x + card.width as i32 <= ws.x + ws.width as i32);
                assert!(card.y + card.height as i32 <= ws.y + ws.height as i32);
                let leader = agent_note_leader(anchor, card, side);
                assert_eq!(leader.len(), 4);
                if side == AgentNoteSide::Right {
                    assert_eq!(
                        card.x,
                        anchor.x + anchor.width as i32 + (24.0 * scale).round() as i32
                    );
                    assert_eq!(leader[0].0, (anchor.x + anchor.width as i32) as f32);
                    assert_eq!(leader[3].0, card.x as f32);
                } else {
                    assert_eq!(
                        card.x + card.width as i32,
                        anchor.x - (24.0 * scale).round() as i32
                    );
                    assert_eq!(leader[0].0, anchor.x as f32);
                    assert_eq!(leader[3].0, (card.x + card.width as i32) as f32);
                }
            }

            // Narrow workspace: neither side fits, so fall back below with >= 44pt clearance.
            let narrow = Rect {
                x: 0,
                y: 0,
                width: (700.0 * scale) as u32,
                height: (900.0 * scale) as u32,
            };
            let anchor = Rect {
                x: px(60.0),
                y: px(200.0),
                width: px(580.0) as u32,
                height: px(150.0) as u32,
            };
            let (card, side) = agent_note_rect(Some(anchor), narrow, cw, ch, scale, &[]);
            assert_eq!(side, AgentNoteSide::Below);
            assert!(card.y >= anchor.y + anchor.height as i32 + (44.0 * scale).round() as i32);
            assert!(!rects_overlap(card, anchor));
            assert!(!rects_overlap(card, tag_for(anchor, narrow, scale)));

            // A label pill sitting just below the anchor (the live test-drive case)
            // must not be covered by the note card.
            let anchor = Rect {
                x: px(500.0),
                y: px(320.0),
                width: px(430.0) as u32,
                height: px(180.0) as u32,
            };
            let label = Rect {
                x: px(500.0),
                y: px(513.0),
                width: px(170.0) as u32,
                height: px(32.0) as u32,
            };
            let (card, _) = agent_note_rect(Some(anchor), ws, cw, ch, scale, &[label]);
            assert!(!rects_overlap(card, label));
            assert!(!rects_overlap(card, anchor));
        }

        // Narrow workspace near the bottom edge flips above with clearance.
        let narrow = Rect {
            x: 0,
            y: 0,
            width: 700,
            height: 900,
        };
        let anchor = Rect {
            x: 60,
            y: 700,
            width: 580,
            height: 150,
        };
        let (card, side) = agent_note_rect(Some(anchor), narrow, 310, 92, 1.0, &[]);
        assert_eq!(side, AgentNoteSide::Above);
        assert!(card.y + card.height as i32 <= anchor.y - 44);
        assert!(!rects_overlap(card, anchor));
    }

    #[test]
    fn teleprompter_load_file_scroll_speed_and_font_controls() {
        let mut tp = TeleprompterState::new();
        assert!(tp.excluded_from_capture);
        assert!(!tp.visible);

        // Load from a real temporary file
        let tmp = std::env::temp_dir().join("deskdive_phase2_teleprompter_test.md");
        std::fs::write(
            &tmp,
            "Here's DeskDive navigating Safari natively without Electron.\n\nNotice the synced agent note explains each click.\n\nNext we'll confirm the destructive API key rotation locally.\n",
        )
        .unwrap();
        tp.load_file(&tmp).unwrap();
        let _ = std::fs::remove_file(&tmp);

        assert!(tp.visible);
        assert_eq!(tp.source_name, "deskdive_phase2_teleprompter_test.md");
        assert_eq!(tp.lines.len(), 3);
        assert_eq!(tp.active_line, 0);

        // Speed clamping
        for _ in 0..20 {
            tp.speed_up();
        }
        assert_eq!(tp.speed, TELEPROMPTER_MAX_SPEED);
        for _ in 0..20 {
            tp.speed_down();
        }
        assert_eq!(tp.speed, TELEPROMPTER_MIN_SPEED);
        tp.set_speed(1.0);

        // Font clamping
        for _ in 0..20 {
            tp.font_up();
        }
        assert_eq!(tp.font_size_pt, TELEPROMPTER_MAX_FONT_PT);
        for _ in 0..20 {
            tp.font_down();
        }
        assert_eq!(tp.font_size_pt, TELEPROMPTER_MIN_FONT_PT);
        tp.set_font_size(15.0);

        // Auto-scroll advances and auto-pauses at end of script
        assert!(tp.toggle_play());
        tp.advance_scroll(1.5);
        assert!(tp.scroll_offset_px > 0.0);
        tp.advance_scroll(10.0);
        assert_eq!(tp.active_line, 2);
        assert!(!tp.playing);

        tp.hide();
        assert!(!tp.visible);
        assert!(!tp.playing);
    }

    #[test]
    fn window_attention_badge_text_uses_label_then_app_then_default() {
        let bounds = Rect {
            x: 100,
            y: 120,
            width: 800,
            height: 600,
        };
        let custom = WindowAttention {
            bounds,
            app: Some("Mail".into()),
            label: Some("Approve sign-in".into()),
        };
        assert_eq!(custom.badge_text(), "Approve sign-in");

        let app_only = WindowAttention {
            bounds,
            app: Some("Mail".into()),
            label: Some("   ".into()),
        };
        assert_eq!(app_only.badge_text(), "Needs you in Mail");

        let bare = WindowAttention {
            bounds,
            app: None,
            label: None,
        };
        assert_eq!(bare.badge_text(), "Needs your attention");
    }

    #[test]
    fn message_bubble_store_stacks_updates_caps_and_dismisses() {
        let mut store = MessageBubbleStore::new();
        assert!(store.push(None, None, "   ", BubbleTone::Info).is_none());

        let b1 = store
            .push(None, Some("Tuile".into()), "Checked TLE-4586", BubbleTone::Info)
            .unwrap();
        let b2 = store
            .push(
                Some("mail-auth".into()),
                Some("Mail".into()),
                "Needs approval",
                BubbleTone::Attention,
            )
            .unwrap();
        assert_eq!(store.list().len(), 2);
        assert_eq!(b1.id, "bubble-1");
        assert_eq!(b2.id, "mail-auth");

        // Updating an existing ID replaces in place without duplicating.
        let updated = store
            .push(
                Some("mail-auth".into()),
                Some("Mail".into()),
                "Approved — continuing",
                BubbleTone::Info,
            )
            .unwrap();
        assert_eq!(store.list().len(), 2);
        assert_eq!(updated.body, "Approved — continuing");

        // Pushing beyond MAX_MESSAGE_BUBBLES evicts oldest.
        for i in 0..6 {
            store.push(None, None, format!("msg {i}"), BubbleTone::Info);
        }
        assert_eq!(store.list().len(), MAX_MESSAGE_BUBBLES);
        assert!(!store.list().iter().any(|b| b.id == b1.id));

        // Dismiss by ID removes one; dismiss(None) clears all.
        let first_id = store.list()[0].id.clone();
        assert_eq!(store.dismiss(Some(&first_id)), 1);
        assert_eq!(store.list().len(), MAX_MESSAGE_BUBBLES - 1);
        assert_eq!(store.dismiss(None), MAX_MESSAGE_BUBBLES - 1);
        assert!(store.list().is_empty());
    }
}
