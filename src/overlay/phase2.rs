//! Phase 2 DeskDive macOS Control HUD models:
//! - Pause & Annotate capture state, drag normalization, and { rect, note } payload
//! - Synchronized Agent On-Screen Notes store and viewport-clamped callout geometry
//! - Floating Teleprompter script loader, auto-scroll, speed, and font controls
//! - Voice toggle provider boundary

use std::path::Path;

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
}
