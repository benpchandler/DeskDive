//! Lightweight resident Control HUD & warm capture host (`deskdive hud-session`).
//!
//! Owns the persistent topmost macOS Control HUD across short-lived `deskdive mcp`
//! and CLI tool calls without ever acquiring `runtime.lock`. Clients hand over
//! activity state, agent notes, and single-display capture requests over a private
//! Unix domain socket (`~/.config/deskdive/run/hud-session.sock`).

use crate::desktop::Rect;
use crate::overlay::{bubbles, hud_control, surfaces};
use image::RgbaImage;
use serde::{Deserialize, Serialize};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Environment variable overriding the Unix socket path (used by tests).
pub const HUD_SOCKET_ENV: &str = "DESKDIVE_HUD_SOCKET";
/// Environment variable disabling auto-spawn of the resident HUD host.
pub const DISABLE_HUD_SESSION_ENV: &str = "DESKDIVE_DISABLE_HUD_SESSION";
/// Optional generic reply hook (HTTP(S) URL or shell command receiving BubbleReply JSON on stdin)
/// invoked when the user replies to a bubble while its originating agent is not actively waiting.
pub const REPLY_HOOK_ENV: &str = "DESKDIVE_REPLY_HOOK";

const MAX_HEADER_BYTES: usize = 1024 * 1024;
const MAX_PAYLOAD_BYTES: usize = 128 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskProgress {
    pub current: u16,
    pub total: u16,
}

impl TaskProgress {
    pub fn normalized(self) -> Option<Self> {
        (self.total > 0).then_some(Self {
            current: self.current.min(self.total),
            total: self.total,
        })
    }

    pub fn as_tuple(self) -> (u16, u16) {
        (self.current, self.total)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HudSessionStatus {
    pub pid: u32,
    pub armed: bool,
    pub active: bool,
    pub current_action: Option<String>,
    pub last_action: Option<String>,
    pub last_action_age_secs: Option<u64>,
    pub hud_window_ids: [u32; 3],
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pin: Option<crate::control::pin::PinSummary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub progress: Option<TaskProgress>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_model: Option<String>,
}

/// Format an active model/client display label for the HUD Quick Panel header.
/// Prefers explicit LLM model name (e.g. `Gemini Neon High · Antigravity`), falling
/// back cleanly to the connected MCP client name when no explicit LLM model is supplied.
pub fn format_active_model(model: Option<&str>, client: Option<&str>) -> Option<String> {
    let m = model.map(str::trim).filter(|s| !s.is_empty());
    let c = client.map(str::trim).filter(|s| !s.is_empty());
    match (m, c) {
        (Some(m), Some(c)) if !m.eq_ignore_ascii_case(c) && !m.to_ascii_lowercase().contains(&c.to_ascii_lowercase()) => {
            Some(format!("{m} · {c}"))
        }
        (Some(m), _) => Some(m.to_owned()),
        (None, Some(c)) => Some(c.to_owned()),
        (None, None) => None,
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum HudSessionCue {
    Target {
        point: (i32, i32),
        #[serde(default, skip_serializing_if = "Option::is_none")]
        bounds: Option<Rect>,
    },
    Click {
        at: (i32, i32),
    },
    Pointer {
        at: (i32, i32),
    },
    Drag {
        from: (i32, i32),
        to: (i32, i32),
    },
    ActionFinished,
}

impl HudSessionCue {
    pub fn from_hud_cue_kind(kind: &crate::overlay::HudCueKind) -> Option<Self> {
        match kind {
            crate::overlay::HudCueKind::Target(target) => Some(Self::Target {
                point: target.point,
                bounds: target.bounds,
            }),
            crate::overlay::HudCueKind::Click { at } => Some(Self::Click { at: *at }),
            crate::overlay::HudCueKind::Pointer { at } => Some(Self::Pointer { at: *at }),
            crate::overlay::HudCueKind::Drag { from, to } => Some(Self::Drag {
                from: *from,
                to: *to,
            }),
            crate::overlay::HudCueKind::ActionFinished => Some(Self::ActionFinished),
            _ => None,
        }
    }

    pub fn into_hud_cue_kind(self) -> crate::overlay::HudCueKind {
        match self {
            Self::Target { point, bounds } => {
                crate::overlay::HudCueKind::Target(crate::overlay::HudTarget { point, bounds })
            }
            Self::Click { at } => crate::overlay::HudCueKind::Click { at },
            Self::Pointer { at } => crate::overlay::HudCueKind::Pointer { at },
            Self::Drag { from, to } => crate::overlay::HudCueKind::Drag { from, to },
            Self::ActionFinished => crate::overlay::HudCueKind::ActionFinished,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum HudSessionRequest {
    Ping,
    SetActivity {
        active: bool,
        action: Option<String>,
    },
    SetAgentNote {
        note: Option<surfaces::AgentNote>,
    },
    SetWindowAttention {
        attention: Option<surfaces::WindowAttention>,
    },
    SetModel {
        model: Option<String>,
    },
    PushBubble {
        id: Option<String>,
        title: Option<String>,
        body: String,
        #[serde(default)]
        tone: bubbles::BubbleTone,
        #[serde(default)]
        owner_id: Option<String>,
        #[serde(default)]
        agent_label: Option<String>,
        #[serde(default)]
        status: bubbles::BubbleAgentStatus,
        #[serde(default)]
        parent_app_pid: Option<u32>,
        #[serde(default)]
        parent_app_name: Option<String>,
        #[serde(default)]
        reply_hook: Option<String>,
    },
    DismissBubble {
        id: Option<String>,
        #[serde(default)]
        owner_id: Option<String>,
    },
    ListBubbles,
    SubmitBubbleReply {
        bubble_id: String,
        text: String,
    },
    WaitBubbleReply {
        owner_id: String,
        bubble_id: String,
        timeout_ms: u64,
    },
    TakeBubbleReplies {
        owner_id: String,
        #[serde(default)]
        bubble_id: Option<String>,
    },
    SetOwnerStatus {
        owner_id: String,
        status: bubbles::BubbleAgentStatus,
    },
    SetPaused {
        paused: bool,
        reason: Option<String>,
    },
    SetProgress {
        step: Option<String>,
        progress: Option<TaskProgress>,
        #[serde(default)]
        done: bool,
    },
    EmitCue {
        cue: HudSessionCue,
    },
    Capture {
        display_id: u32,
        bounds: Rect,
        target_size: Option<(u32, u32)>,
    },
    Revoke,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum HudSessionResponse {
    Status(HudSessionStatus),
    Captured {
        width: u32,
        height: u32,
        warm: bool,
        elapsed_ms: u64,
    },
    CaptureUnavailable {
        reason: String,
    },
    Bubbles {
        bubbles: Vec<bubbles::MessageBubble>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pushed_id: Option<String>,
    },
    BubbleReply {
        reply: Option<bubbles::BubbleReply>,
        timed_out: bool,
    },
    BubbleReplies {
        replies: Vec<bubbles::BubbleReply>,
    },
    Revoked,
    Error {
        message: String,
    },
}

/// Default private socket path for the resident HUD host.
pub fn default_socket_path() -> io::Result<PathBuf> {
    if let Some(custom) = std::env::var_os(HUD_SOCKET_ENV)
        && !custom.is_empty()
    {
        return Ok(PathBuf::from(custom));
    }
    let dir = crate::config::default_config_dir()
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "config directory"))?
        .join("run");
    Ok(dir.join("hud-session.sock"))
}

/// Host abstraction so `hud-session` server logic can be thoroughly unit-tested
/// without touching AppKit or ScreenCaptureKit.
pub trait HudSessionHost: Send + Sync + 'static {
    fn show_status(&self, active: bool, text: String, progress: Option<(u16, u16)>);
    fn set_paused(&self, paused: bool, text: String, progress: Option<(u16, u16)>);
    fn set_agent_note(&self, note: Option<surfaces::AgentNote>);
    fn set_window_attention(&self, attention: Option<surfaces::WindowAttention>);
    fn set_active_model(&self, model: Option<String>);
    fn sync_bubbles(&self, bubbles: &[bubbles::MessageBubble]);
    fn bind_bubble_dismiss(&self, _cb: std::sync::Arc<dyn Fn(Option<String>) + Send + Sync>) {}
    fn bind_bubble_reply(&self, _cb: std::sync::Arc<dyn Fn(String, String) + Send + Sync>) {}
    fn emit_cue(&self, cue: HudSessionCue);
    fn dismiss(&self);
    fn hud_window_ids(&self) -> [u32; 3];
    fn capture(
        &self,
        display_id: u32,
        bounds: Rect,
        target_size: Option<(u32, u32)>,
    ) -> Result<(RgbaImage, bool), String>;
    fn stop_stream(&self);
}

/// Live host backed by the native macOS Control HUD and resident ScreenCaptureKit stream.
pub struct NativeHudSessionHost;

impl HudSessionHost for NativeHudSessionHost {
    fn show_status(&self, active: bool, text: String, progress: Option<(u16, u16)>) {
        crate::overlay::set_live_hud_activity(active, Some(text), progress);
    }

    fn set_paused(&self, paused: bool, text: String, progress: Option<(u16, u16)>) {
        crate::overlay::set_live_hud_paused(paused, Some(text), progress);
    }

    fn set_agent_note(&self, note: Option<surfaces::AgentNote>) {
        crate::overlay::publish_live_agent_note(note);
    }

    fn set_window_attention(&self, attention: Option<surfaces::WindowAttention>) {
        crate::overlay::publish_live_window_attention(attention);
    }

    fn set_active_model(&self, model: Option<String>) {
        crate::overlay::set_live_hud_model(model);
    }

    fn sync_bubbles(&self, bubbles: &[bubbles::MessageBubble]) {
        crate::overlay::sync_live_bubbles(bubbles);
    }

    fn bind_bubble_dismiss(&self, cb: std::sync::Arc<dyn Fn(Option<String>) + Send + Sync>) {
        crate::overlay::set_bubble_dismiss_handler(move |id| cb(id));
    }

    fn bind_bubble_reply(&self, cb: std::sync::Arc<dyn Fn(String, String) + Send + Sync>) {
        crate::overlay::set_bubble_reply_handler(move |id, text| cb(id, text));
    }

    fn emit_cue(&self, cue: HudSessionCue) {
        crate::overlay::emit_live_hud_cue(cue.into_hud_cue_kind());
    }

    fn dismiss(&self) {
        crate::overlay::sync_live_bubbles(&[]);
        crate::overlay::publish_live_window_attention(None);
        crate::overlay::dismiss_live_hud();
    }

    fn hud_window_ids(&self) -> [u32; 3] {
        #[cfg(target_os = "macos")]
        {
            crate::desktop::macos::current_hud_window_ids()
        }
        #[cfg(not(target_os = "macos"))]
        {
            [0; 3]
        }
    }

    fn capture(
        &self,
        display_id: u32,
        bounds: Rect,
        target_size: Option<(u32, u32)>,
    ) -> Result<(RgbaImage, bool), String> {
        #[cfg(target_os = "macos")]
        {
            crate::desktop::macos::capture_for_hud_session(display_id, bounds, target_size)
                .map_err(|e| e.to_string())
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = (display_id, bounds, target_size);
            Err("resident capture is only supported on macOS".into())
        }
    }

    fn stop_stream(&self) {
        #[cfg(target_os = "macos")]
        crate::desktop::macos::stop_resident_stream();
    }
}

/// Keep the pill in Emerald "Working…" briefly between consecutive tool calls
/// while the agent is reading a screenshot and planning the next step.
const ACTIVE_HOLD_WINDOW: Duration = Duration::from_secs(10);
/// Keep an explicit `hud_progress` step active while the agent thinks or inspects
/// results before automatically settling back to quiet `Ready`.
const PROGRESS_HOLD_WINDOW: Duration = Duration::from_secs(25);
/// Auto-clear amber "Paused · You have control" if no client refreshes or clears
/// the pause (e.g. a short-lived MCP client yielded on takeover and then exited).
const PAUSED_HOLD_WINDOW: Duration = Duration::from_secs(4);

struct SessionState {
    armed: bool,
    active: bool,
    active_hold_until: Option<Instant>,
    paused: bool,
    paused_until: Option<Instant>,
    pause_reason: Option<String>,
    current_action: Option<String>,
    last_action: Option<String>,
    last_action_at: Option<Instant>,
    progress: Option<TaskProgress>,
    step_override: Option<String>,
    active_model: Option<String>,
    bubbles: bubbles::MessageBubbleStore,
}

impl SessionState {
    fn new() -> Self {
        Self {
            armed: true,
            active: false,
            active_hold_until: None,
            paused: false,
            paused_until: None,
            pause_reason: None,
            current_action: None,
            last_action: None,
            last_action_at: None,
            progress: None,
            step_override: None,
            active_model: None,
            bubbles: bubbles::MessageBubbleStore::new(),
        }
    }

    fn is_working(&self) -> bool {
        !self.paused
            && (self.active
                || self
                    .active_hold_until
                    .is_some_and(|until| Instant::now() < until))
    }

    fn active_progress(&self) -> Option<(u16, u16)> {
        if self.paused || self.is_working() {
            self.progress.map(TaskProgress::as_tuple)
        } else {
            None
        }
    }

    fn clear_expired_hold(&mut self) -> bool {
        let now = Instant::now();
        if self.paused && self.paused_until.is_some_and(|until| now >= until) {
            self.paused = false;
            self.paused_until = None;
            self.pause_reason = None;
            return true;
        }
        if !self.active
            && !self.paused
            && self
                .active_hold_until
                .is_some_and(|until| now >= until)
        {
            self.active_hold_until = None;
            self.progress = None;
            self.step_override = None;
            return true;
        }
        false
    }

    fn status(&self, hud_window_ids: [u32; 3]) -> HudSessionStatus {
        HudSessionStatus {
            pid: std::process::id(),
            armed: self.armed,
            active: self.active,
            current_action: self.current_action.clone(),
            last_action: self.last_action.clone(),
            last_action_age_secs: self.last_action_at.map(|t| t.elapsed().as_secs()),
            hud_window_ids,
            pin: crate::control::pin::active_summary(),
            progress: self.progress,
            step: self.step_override.clone(),
            active_model: self.active_model.clone(),
        }
    }

    fn formatted_hud_text(&self) -> String {
        let prefix = self
            .active_progress()
            .map(|(cur, total)| format!("{cur}/{total} · "));
        if self.paused {
            let reason = self
                .pause_reason
                .clone()
                .unwrap_or_else(|| "Paused · You have control".into());
            return match prefix {
                Some(p) => format!("{p}{reason}"),
                None => reason,
            };
        }
        let pin = crate::control::pin::active_summary();
        if let Some(step) = self.step_override.as_deref().filter(|_| self.is_working()) {
            let trimmed = step.trim_end_matches(['…', '.']);
            let mut body = if self.active
                && let Some(action) = self
                    .current_action
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            {
                let verb = hud_control::format_active_status_with_pin(Some(action), None);
                let verb = verb.strip_prefix("Working · ").unwrap_or(&verb);
                format!("{trimmed} · {verb}")
            } else {
                format!("{trimmed}…")
            };
            if let Some(summary) = pin.as_ref() {
                let total = summary.procs.len();
                let noun = if total == 1 { "app" } else { "apps" };
                body.push_str(&format!(" · Pinned: {total} {noun}"));
            }
            return match prefix {
                Some(p) => format!("{p}{body}"),
                None => body,
            };
        }
        if self.active {
            let body = hud_control::format_active_status_with_pin(
                self.current_action.as_deref(),
                pin.as_ref(),
            );
            match prefix {
                Some(p) => format!("{p}{body}"),
                None => body,
            }
        } else if self.is_working() {
            let body = hud_control::format_active_status_with_pin(None, pin.as_ref());
            match prefix {
                Some(p) => format!("{p}{body}"),
                None => body,
            }
        } else {
            hud_control::format_idle_status_with_pin(
                self.last_action.as_deref(),
                self.last_action_at.map(|t| t.elapsed()),
                pin.as_ref(),
            )
        }
    }
}

#[cfg(unix)]
mod unix_impl {
    use super::*;
    use std::collections::HashMap;
    use std::io::{Read, Write};
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    use std::os::unix::net::UnixStream as StdUnixStream;
    use std::sync::Mutex as StdMutex;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{UnixListener, UnixStream};
    use tokio::sync::{Mutex, oneshot, watch};

    type ReplyWaiterMap = Arc<StdMutex<HashMap<String, Vec<oneshot::Sender<bubbles::BubbleReply>>>>>;

    async fn send_async(
        path: &Path,
        request: &HudSessionRequest,
        timeout: Duration,
    ) -> io::Result<HudSessionResponse> {
        let mut stream = tokio::time::timeout(timeout, UnixStream::connect(path))
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "hud-session connect timed out"))??;
        let json = serde_json::to_vec(request)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
        tokio::time::timeout(timeout, async {
            stream.write_all(&(json.len() as u32).to_be_bytes()).await?;
            stream.write_all(&json).await?;
            stream.flush().await?;
            let mut len_buf = [0u8; 4];
            stream.read_exact(&mut len_buf).await?;
            let len = u32::from_be_bytes(len_buf) as usize;
            if len == 0 || len > MAX_HEADER_BYTES {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "invalid hud-session response length",
                ));
            }
            let mut buf = vec![0u8; len];
            stream.read_exact(&mut buf).await?;
            serde_json::from_slice(&buf)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))
        })
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "hud-session request timed out"))?
    }

    fn spawn_reply_hook(hook: String, reply: bubbles::BubbleReply) {
        tokio::spawn(async move {
            let trimmed = hook.trim().to_owned();
            if trimmed.is_empty() {
                return;
            }
            if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
                if let Ok(client) = reqwest::Client::builder()
                    .timeout(Duration::from_secs(5))
                    .build()
                {
                    let _ = client.post(&trimmed).json(&reply).send().await;
                }
                return;
            }
            let Ok(payload) = serde_json::to_vec(&reply) else {
                return;
            };
            let mut cmd = tokio::process::Command::new("/bin/sh");
            cmd.args(["-c", &trimmed])
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null());
            if let Ok(mut child) = cmd.spawn() {
                if let Some(mut stdin) = child.stdin.take() {
                    let _ = stdin.write_all(&payload).await;
                    let _ = stdin.shutdown().await;
                }
                let _ = tokio::time::timeout(Duration::from_secs(5), child.wait()).await;
            }
        });
    }

    async fn dispatch_bubble_reply(
        state: &Arc<Mutex<SessionState>>,
        waiters: &ReplyWaiterMap,
        host: &Arc<dyn HudSessionHost>,
        bubble_id: String,
        text: String,
    ) -> Option<bubbles::BubbleReply> {
        let target = bubble_id.trim().to_owned();
        if target.is_empty() || text.trim().is_empty() {
            return None;
        }
        let live_senders: Vec<oneshot::Sender<bubbles::BubbleReply>> = {
            let mut map = waiters.lock().unwrap();
            map.remove(&target)
                .unwrap_or_default()
                .into_iter()
                .filter(|tx| !tx.is_closed())
                .collect()
        };
        let has_waiter = !live_senders.is_empty();
        let (reply, hook, bubbles) = {
            let mut s = state.lock().await;
            let Some((reply, hook)) = s.bubbles.submit_reply(&target, &text, has_waiter) else {
                return None;
            };
            if has_waiter {
                s.bubbles
                    .set_bubble_status(&target, None, bubbles::BubbleAgentStatus::Active);
            }
            (reply, hook, s.bubbles.list())
        };
        host.sync_bubbles(&bubbles);
        if has_waiter {
            for tx in live_senders {
                let _ = tx.send(reply.clone());
            }
        } else if let Some(hook) = hook {
            spawn_reply_hook(hook, reply.clone());
        }
        Some(reply)
    }

    fn ensure_parent_dir(path: &Path) -> io::Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(parent)?;
        }
        Ok(())
    }

    async fn read_request(stream: &mut UnixStream) -> io::Result<HudSessionRequest> {
        let mut len_buf = [0u8; 4];
        stream.read_exact(&mut len_buf).await?;
        let len = u32::from_be_bytes(len_buf) as usize;
        if len == 0 || len > MAX_HEADER_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid hud-session request length",
            ));
        }
        let mut buf = vec![0u8; len];
        stream.read_exact(&mut buf).await?;
        serde_json::from_slice(&buf)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))
    }

    async fn write_response(
        stream: &mut UnixStream,
        response: &HudSessionResponse,
        payload: Option<&[u8]>,
    ) -> io::Result<()> {
        let json = serde_json::to_vec(response)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
        stream.write_all(&(json.len() as u32).to_be_bytes()).await?;
        stream.write_all(&json).await?;
        if let Some(bytes) = payload {
            stream
                .write_all(&(bytes.len() as u32).to_be_bytes())
                .await?;
            stream.write_all(bytes).await?;
        }
        stream.flush().await
    }

    fn send_sync(
        path: &Path,
        request: &HudSessionRequest,
        timeout: Duration,
    ) -> io::Result<(HudSessionResponse, Option<Vec<u8>>)> {
        let mut stream = StdUnixStream::connect(path)?;
        stream.set_read_timeout(Some(timeout))?;
        stream.set_write_timeout(Some(timeout))?;
        let json = serde_json::to_vec(request)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
        stream.write_all(&(json.len() as u32).to_be_bytes())?;
        stream.write_all(&json)?;
        stream.flush()?;

        let mut len_buf = [0u8; 4];
        stream.read_exact(&mut len_buf)?;
        let len = u32::from_be_bytes(len_buf) as usize;
        if len == 0 || len > MAX_HEADER_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid hud-session response length",
            ));
        }
        let mut buf = vec![0u8; len];
        stream.read_exact(&mut buf)?;
        let response: HudSessionResponse = serde_json::from_slice(&buf)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
        let payload = if matches!(response, HudSessionResponse::Captured { .. }) {
            let mut plen_buf = [0u8; 4];
            stream.read_exact(&mut plen_buf)?;
            let plen = u32::from_be_bytes(plen_buf) as usize;
            if plen > MAX_PAYLOAD_BYTES {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "hud-session capture payload too large",
                ));
            }
            let mut pbuf = vec![0u8; plen];
            stream.read_exact(&mut pbuf)?;
            Some(pbuf)
        } else {
            None
        };
        Ok((response, payload))
    }

    struct SocketGuard(PathBuf);
    impl Drop for SocketGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    /// Run the resident `hud-session` server on `socket_path` until revoked via
    /// socket request, HUD Stop button (`revoke_rx`), or signal.
    pub async fn serve_on_socket(
        socket_path: PathBuf,
        host: Arc<dyn HudSessionHost>,
        mut revoke_rx: watch::Receiver<bool>,
    ) -> io::Result<()> {
        ensure_parent_dir(&socket_path)?;
        if socket_path.exists() {
            // If an existing resident responds to Ping, do not clobber it.
            if send_sync(
                &socket_path,
                &HudSessionRequest::Ping,
                Duration::from_millis(250),
            )
            .is_ok()
            {
                return Ok(());
            }
            let _ = std::fs::remove_file(&socket_path);
        }
        let listener = UnixListener::bind(&socket_path)?;
        let _ = std::fs::set_permissions(&socket_path, std::fs::Permissions::from_mode(0o600));
        let _guard = SocketGuard(socket_path);

        let state = Arc::new(Mutex::new(SessionState::new()));
        let reply_waiters: ReplyWaiterMap = Arc::new(StdMutex::new(HashMap::new()));
        let (stop_tx, mut stop_rx) = watch::channel(false);

        // Keep hud-session's bubble store synchronized when the user clicks × or
        // "Dismiss all" directly on the native macOS bubbles panel.
        {
            let state_for_dismiss = state.clone();
            let rt_handle = tokio::runtime::Handle::current();
            host.bind_bubble_dismiss(Arc::new(move |id| {
                let state = state_for_dismiss.clone();
                rt_handle.spawn(async move {
                    state.lock().await.bubbles.dismiss(id.as_deref());
                });
            }));
        }

        // Route replies typed into native macOS bubbles directly through the exact same
        // serialized dispatcher used by SubmitBubbleReply IPC.
        {
            let state_for_reply = state.clone();
            let waiters_for_reply = reply_waiters.clone();
            let host_for_reply = host.clone();
            let rt_handle = tokio::runtime::Handle::current();
            host.bind_bubble_reply(Arc::new(move |bubble_id, text| {
                let state = state_for_reply.clone();
                let waiters = waiters_for_reply.clone();
                let host = host_for_reply.clone();
                rt_handle.spawn(async move {
                    let _ = dispatch_bubble_reply(&state, &waiters, &host, bubble_id, text).await;
                });
            }));
        }

        // Immediately show the quiet muted Ready HUD.
        {
            let text = state.lock().await.formatted_hud_text();
            host.show_status(false, text, None);
        }

        let mut ticker = tokio::time::interval(Duration::from_secs(1));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        loop {
            if *revoke_rx.borrow() {
                break;
            }
            tokio::select! {
                biased;
                _ = revoke_rx.changed() => {
                    if *revoke_rx.borrow() {
                        break;
                    }
                }
                _ = stop_rx.changed() => {
                    if *stop_rx.borrow() {
                        break;
                    }
                }
                _ = ticker.tick() => {
                    let mut s = state.lock().await;
                    let expired = s.clear_expired_hold();
                    if s.armed && !s.active && !s.paused && (s.last_action_at.is_some() || expired) {
                        let working = s.is_working();
                        let text = s.formatted_hud_text();
                        let progress = s.active_progress();
                        drop(s);
                        host.show_status(working, text, progress);
                    }
                }
                accept = listener.accept() => {
                    let Ok((mut stream, _)) = accept else {
                        continue;
                    };
                    let state = state.clone();
                    let reply_waiters = reply_waiters.clone();
                    let host = host.clone();
                    let stop_tx = stop_tx.clone();
                    let mut conn_stop_rx = stop_rx.clone();
                    tokio::spawn(async move {
                        let Ok(req) = read_request(&mut stream).await else {
                            return;
                        };
                        match req {
                            HudSessionRequest::Ping => {
                                let status = state.lock().await.status(host.hud_window_ids());
                                let _ = write_response(&mut stream, &HudSessionResponse::Status(status), None).await;
                            }
                            HudSessionRequest::SetActivity { active, action } => {
                                let (paused, working, text, progress, status) = {
                                    let mut s = state.lock().await;
                                    s.active = active;
                                    if active {
                                        s.current_action = action;
                                        s.active_hold_until = None;
                                    } else {
                                        if !s.paused {
                                            let completed = action.or_else(|| s.current_action.take());
                                            if let Some(done) = completed {
                                                s.last_action = Some(done);
                                            }
                                            s.last_action_at = Some(Instant::now());
                                            let hold = if s.progress.is_some() || s.step_override.is_some() {
                                                PROGRESS_HOLD_WINDOW
                                            } else {
                                                ACTIVE_HOLD_WINDOW
                                            };
                                            s.active_hold_until = Some(Instant::now() + hold);
                                        }
                                        s.current_action = None;
                                    }
                                    (
                                        s.paused,
                                        s.is_working(),
                                        s.formatted_hud_text(),
                                        s.active_progress(),
                                        s.status(host.hud_window_ids()),
                                    )
                                };
                                if !paused {
                                    host.show_status(working, text, progress);
                                }
                                let _ = write_response(&mut stream, &HudSessionResponse::Status(status), None).await;
                            }
                            HudSessionRequest::SetPaused { paused, reason } => {
                                let (working, text, progress, status) = {
                                    let mut s = state.lock().await;
                                    s.paused = paused;
                                    s.paused_until =
                                        paused.then(|| Instant::now() + PAUSED_HOLD_WINDOW);
                                    s.pause_reason = if paused {
                                        reason.or_else(|| Some("Paused · You have control".into()))
                                    } else {
                                        None
                                    };
                                    if paused {
                                        s.active = false;
                                        s.active_hold_until = None;
                                        s.current_action = None;
                                    } else if s.progress.is_some() || s.step_override.is_some() {
                                        s.active_hold_until = Some(Instant::now() + PROGRESS_HOLD_WINDOW);
                                    }
                                    (
                                        s.is_working(),
                                        s.formatted_hud_text(),
                                        s.active_progress(),
                                        s.status(host.hud_window_ids()),
                                    )
                                };
                                if paused {
                                    host.set_paused(true, text, progress);
                                } else {
                                    host.show_status(working, text, progress);
                                }
                                let _ = write_response(&mut stream, &HudSessionResponse::Status(status), None).await;
                            }
                            HudSessionRequest::SetProgress { step, progress, done } => {
                                let (paused, working, text, active_prog, status) = {
                                    let mut s = state.lock().await;
                                    if done {
                                        s.progress = None;
                                        s.step_override = None;
                                        s.active_hold_until = None;
                                    } else {
                                        if let Some(p) = progress {
                                            s.progress = p.normalized();
                                        }
                                        if let Some(label) = step {
                                            let trimmed = label.trim().to_owned();
                                            s.step_override = (!trimmed.is_empty()).then_some(trimmed);
                                        }
                                        s.active_hold_until =
                                            Some(Instant::now() + PROGRESS_HOLD_WINDOW);
                                    }
                                    (
                                        s.paused,
                                        s.is_working(),
                                        s.formatted_hud_text(),
                                        s.active_progress(),
                                        s.status(host.hud_window_ids()),
                                    )
                                };
                                if !paused {
                                    host.show_status(working, text, active_prog);
                                } else {
                                    host.set_paused(true, text, active_prog);
                                }
                                let _ = write_response(&mut stream, &HudSessionResponse::Status(status), None).await;
                            }
                            HudSessionRequest::SetAgentNote { note } => {
                                host.set_agent_note(note);
                                let status = state.lock().await.status(host.hud_window_ids());
                                let _ = write_response(&mut stream, &HudSessionResponse::Status(status), None).await;
                            }
                            HudSessionRequest::SetWindowAttention { attention } => {
                                host.set_window_attention(attention);
                                let status = state.lock().await.status(host.hud_window_ids());
                                let _ = write_response(&mut stream, &HudSessionResponse::Status(status), None).await;
                            }
                            HudSessionRequest::SetModel { model } => {
                                let normalized = model
                                    .map(|s| s.trim().to_owned())
                                    .filter(|s| !s.is_empty());
                                let status = {
                                    let mut s = state.lock().await;
                                    s.active_model = normalized.clone();
                                    s.status(host.hud_window_ids())
                                };
                                host.set_active_model(normalized);
                                let _ = write_response(&mut stream, &HudSessionResponse::Status(status), None).await;
                            }
                            HudSessionRequest::PushBubble {
                                id,
                                title,
                                body,
                                tone,
                                owner_id,
                                agent_label,
                                status,
                                parent_app_pid,
                                parent_app_name,
                                reply_hook,
                            } => {
                                let (pushed_id, bubbles) = {
                                    let mut s = state.lock().await;
                                    let pushed = s.bubbles.push_owned(bubbles::BubblePushSpec {
                                        id,
                                        title,
                                        body,
                                        tone,
                                        owner_id,
                                        agent_label,
                                        status,
                                        parent_app_pid,
                                        parent_app_name,
                                        reply_hook,
                                    });
                                    (pushed.map(|b| b.id), s.bubbles.list())
                                };
                                host.sync_bubbles(&bubbles);
                                let _ = write_response(
                                    &mut stream,
                                    &HudSessionResponse::Bubbles { bubbles, pushed_id },
                                    None,
                                )
                                .await;
                            }
                            HudSessionRequest::DismissBubble { id, owner_id } => {
                                let res = {
                                    let mut s = state.lock().await;
                                    s.bubbles
                                        .dismiss_owned(id.as_deref(), owner_id.as_deref())
                                        .map(|_| s.bubbles.list())
                                };
                                match res {
                                    Ok(bubbles) => {
                                        host.sync_bubbles(&bubbles);
                                        let _ = write_response(
                                            &mut stream,
                                            &HudSessionResponse::Bubbles {
                                                bubbles,
                                                pushed_id: None,
                                            },
                                            None,
                                        )
                                        .await;
                                    }
                                    Err(message) => {
                                        let _ = write_response(
                                            &mut stream,
                                            &HudSessionResponse::Error { message },
                                            None,
                                        )
                                        .await;
                                    }
                                }
                            }
                            HudSessionRequest::ListBubbles => {
                                let bubbles = state.lock().await.bubbles.list();
                                let _ = write_response(
                                    &mut stream,
                                    &HudSessionResponse::Bubbles {
                                        bubbles,
                                        pushed_id: None,
                                    },
                                    None,
                                )
                                .await;
                            }
                            HudSessionRequest::SubmitBubbleReply { bubble_id, text } => {
                                let reply = dispatch_bubble_reply(
                                    &state,
                                    &reply_waiters,
                                    &host,
                                    bubble_id,
                                    text,
                                )
                                .await;
                                match reply {
                                    Some(reply) => {
                                        let _ = write_response(
                                            &mut stream,
                                            &HudSessionResponse::BubbleReply {
                                                reply: Some(reply),
                                                timed_out: false,
                                            },
                                            None,
                                        )
                                        .await;
                                    }
                                    None => {
                                        let _ = write_response(
                                            &mut stream,
                                            &HudSessionResponse::Error {
                                                message: "Unknown bubble or empty reply".into(),
                                            },
                                            None,
                                        )
                                        .await;
                                    }
                                }
                            }
                            HudSessionRequest::WaitBubbleReply {
                                owner_id,
                                bubble_id,
                                timeout_ms,
                            } => {
                                let target = bubble_id.trim().to_owned();
                                let prep = {
                                    let mut s = state.lock().await;
                                    if let Err(message) = s.bubbles.verify_owner(&target, &owner_id)
                                    {
                                        Err(message)
                                    } else {
                                        let queued = s
                                            .bubbles
                                            .take_replies(&owner_id, Some(&target));
                                        if let Some(reply) = queued.into_iter().next() {
                                            let changed = s.bubbles.set_bubble_status(
                                                &target,
                                                Some(&owner_id),
                                                bubbles::BubbleAgentStatus::Active,
                                            );
                                            let sync = changed.then(|| s.bubbles.list());
                                            Ok((Some(reply), None, sync))
                                        } else {
                                            let (tx, rx) = oneshot::channel();
                                            reply_waiters
                                                .lock()
                                                .unwrap()
                                                .entry(target.clone())
                                                .or_default()
                                                .push(tx);
                                            s.bubbles.set_bubble_status(
                                                &target,
                                                Some(&owner_id),
                                                bubbles::BubbleAgentStatus::Waiting,
                                            );
                                            Ok((None, Some(rx), Some(s.bubbles.list())))
                                        }
                                    }
                                };
                                match prep {
                                    Err(message) => {
                                        let _ = write_response(
                                            &mut stream,
                                            &HudSessionResponse::Error { message },
                                            None,
                                        )
                                        .await;
                                    }
                                    Ok((Some(reply), _, sync)) => {
                                        if let Some(bubbles) = sync {
                                            host.sync_bubbles(&bubbles);
                                        }
                                        let _ = write_response(
                                            &mut stream,
                                            &HudSessionResponse::BubbleReply {
                                                reply: Some(reply),
                                                timed_out: false,
                                            },
                                            None,
                                        )
                                        .await;
                                    }
                                    Ok((None, Some(rx), bubbles)) => {
                                        if let Some(bubbles) = bubbles {
                                            host.sync_bubbles(&bubbles);
                                        }
                                        let wait = Duration::from_millis(timeout_ms.clamp(10, 600_000));
                                        let outcome = tokio::select! {
                                            res = rx => res.ok(),
                                            _ = tokio::time::sleep(wait) => None,
                                            _ = conn_stop_rx.changed() => None,
                                        };
                                        if outcome.is_none() {
                                            {
                                                let mut map = reply_waiters.lock().unwrap();
                                                if let Some(list) = map.get_mut(&target) {
                                                    list.retain(|tx| !tx.is_closed());
                                                    if list.is_empty() {
                                                        map.remove(&target);
                                                    }
                                                }
                                            }
                                            let bubbles = {
                                                let mut s = state.lock().await;
                                                s.bubbles.set_bubble_status(
                                                    &target,
                                                    Some(&owner_id),
                                                    bubbles::BubbleAgentStatus::Active,
                                                );
                                                s.bubbles.list()
                                            };
                                            host.sync_bubbles(&bubbles);
                                        }
                                        let _ = write_response(
                                            &mut stream,
                                            &HudSessionResponse::BubbleReply {
                                                timed_out: outcome.is_none(),
                                                reply: outcome,
                                            },
                                            None,
                                        )
                                        .await;
                                    }
                                    Ok((None, None, _)) => {}
                                }
                            }
                            HudSessionRequest::TakeBubbleReplies {
                                owner_id,
                                bubble_id,
                            } => {
                                let replies = {
                                    let mut s = state.lock().await;
                                    s.bubbles.take_replies(&owner_id, bubble_id.as_deref())
                                };
                                let _ = write_response(
                                    &mut stream,
                                    &HudSessionResponse::BubbleReplies { replies },
                                    None,
                                )
                                .await;
                            }
                            HudSessionRequest::SetOwnerStatus { owner_id, status } => {
                                let (changed, bubbles) = {
                                    let mut s = state.lock().await;
                                    let changed = s.bubbles.set_owner_status(&owner_id, status);
                                    (changed, s.bubbles.list())
                                };
                                if changed {
                                    host.sync_bubbles(&bubbles);
                                }
                                let _ = write_response(
                                    &mut stream,
                                    &HudSessionResponse::Bubbles {
                                        bubbles,
                                        pushed_id: None,
                                    },
                                    None,
                                )
                                .await;
                            }
                            HudSessionRequest::EmitCue { cue } => {
                                host.emit_cue(cue);
                                let status = state.lock().await.status(host.hud_window_ids());
                                let _ = write_response(&mut stream, &HudSessionResponse::Status(status), None).await;
                            }
                            HudSessionRequest::Capture { display_id, bounds, target_size } => {
                                let started = Instant::now();
                                let host_clone = host.clone();
                                let captured = tokio::task::spawn_blocking(move || {
                                    host_clone.capture(display_id, bounds, target_size)
                                }).await;
                                match captured {
                                    Ok(Ok((img, warm))) => {
                                        let (width, height) = img.dimensions();
                                        let raw = img.into_raw();
                                        let resp = HudSessionResponse::Captured {
                                            width,
                                            height,
                                            warm,
                                            elapsed_ms: started.elapsed().as_millis() as u64,
                                        };
                                        let _ = write_response(&mut stream, &resp, Some(&raw)).await;
                                    }
                                    Ok(Err(reason)) => {
                                        let _ = write_response(&mut stream, &HudSessionResponse::CaptureUnavailable { reason }, None).await;
                                    }
                                    Err(err) => {
                                        let _ = write_response(&mut stream, &HudSessionResponse::CaptureUnavailable { reason: err.to_string() }, None).await;
                                    }
                                }
                            }
                            HudSessionRequest::Revoke => {
                                state.lock().await.armed = false;
                                let _ = write_response(&mut stream, &HudSessionResponse::Revoked, None).await;
                                let _ = stop_tx.send(true);
                            }
                        }
                    });
                }
            }
        }

        host.stop_stream();
        host.dismiss();
        Ok(())
    }

    pub fn ping_at(path: &Path) -> io::Result<HudSessionStatus> {
        match send_sync(path, &HudSessionRequest::Ping, Duration::from_millis(400))? {
            (HudSessionResponse::Status(s), _) => {
                register_canvas(&s);
                Ok(s)
            }
            (other, _) => Err(io::Error::other(format!(
                "unexpected ping reply: {other:?}"
            ))),
        }
    }

    pub fn set_activity_at(
        path: &Path,
        active: bool,
        action: Option<String>,
    ) -> io::Result<HudSessionStatus> {
        match send_sync(
            path,
            &HudSessionRequest::SetActivity { active, action },
            Duration::from_millis(500),
        )? {
            (HudSessionResponse::Status(s), _) => {
                register_canvas(&s);
                Ok(s)
            }
            (other, _) => Err(io::Error::other(format!(
                "unexpected set_activity reply: {other:?}"
            ))),
        }
    }

    pub fn set_agent_note_at(
        path: &Path,
        note: Option<surfaces::AgentNote>,
    ) -> io::Result<HudSessionStatus> {
        match send_sync(
            path,
            &HudSessionRequest::SetAgentNote { note },
            Duration::from_millis(500),
        )? {
            (HudSessionResponse::Status(s), _) => {
                register_canvas(&s);
                Ok(s)
            }
            (other, _) => Err(io::Error::other(format!(
                "unexpected set_agent_note reply: {other:?}"
            ))),
        }
    }

    pub fn set_window_attention_at(
        path: &Path,
        attention: Option<surfaces::WindowAttention>,
    ) -> io::Result<HudSessionStatus> {
        match send_sync(
            path,
            &HudSessionRequest::SetWindowAttention { attention },
            Duration::from_millis(500),
        )? {
            (HudSessionResponse::Status(s), _) => {
                register_canvas(&s);
                Ok(s)
            }
            (other, _) => Err(io::Error::other(format!(
                "unexpected set_window_attention reply: {other:?}"
            ))),
        }
    }

    pub fn set_model_at(path: &Path, model: Option<String>) -> io::Result<HudSessionStatus> {
        match send_sync(
            path,
            &HudSessionRequest::SetModel { model },
            Duration::from_millis(500),
        )? {
            (HudSessionResponse::Status(s), _) => {
                register_canvas(&s);
                Ok(s)
            }
            (other, _) => Err(io::Error::other(format!(
                "unexpected set_model reply: {other:?}"
            ))),
        }
    }

    pub fn push_bubble_spec_at(
        path: &Path,
        spec: bubbles::BubblePushSpec,
    ) -> io::Result<(Option<String>, Vec<bubbles::MessageBubble>)> {
        match send_sync(
            path,
            &HudSessionRequest::PushBubble {
                id: spec.id,
                title: spec.title,
                body: spec.body,
                tone: spec.tone,
                owner_id: spec.owner_id,
                agent_label: spec.agent_label,
                status: spec.status,
                parent_app_pid: spec.parent_app_pid,
                parent_app_name: spec.parent_app_name,
                reply_hook: spec.reply_hook,
            },
            Duration::from_millis(500),
        )? {
            (HudSessionResponse::Bubbles { bubbles, pushed_id }, _) => Ok((pushed_id, bubbles)),
            (HudSessionResponse::Error { message }, _) => Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                message,
            )),
            (other, _) => Err(io::Error::other(format!(
                "unexpected push_bubble reply: {other:?}"
            ))),
        }
    }

    pub fn push_bubble_at(
        path: &Path,
        id: Option<String>,
        title: Option<String>,
        body: String,
        tone: bubbles::BubbleTone,
    ) -> io::Result<Vec<bubbles::MessageBubble>> {
        push_bubble_spec_at(
            path,
            bubbles::BubblePushSpec {
                id,
                title,
                body,
                tone,
                ..Default::default()
            },
        )
        .map(|(_, bubbles)| bubbles)
    }

    pub fn dismiss_bubble_owned_at(
        path: &Path,
        id: Option<String>,
        owner_id: Option<String>,
    ) -> io::Result<Vec<bubbles::MessageBubble>> {
        match send_sync(
            path,
            &HudSessionRequest::DismissBubble { id, owner_id },
            Duration::from_millis(500),
        )? {
            (HudSessionResponse::Bubbles { bubbles, .. }, _) => Ok(bubbles),
            (HudSessionResponse::Error { message }, _) => Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                message,
            )),
            (other, _) => Err(io::Error::other(format!(
                "unexpected dismiss_bubble reply: {other:?}"
            ))),
        }
    }

    pub fn dismiss_bubble_at(
        path: &Path,
        id: Option<String>,
    ) -> io::Result<Vec<bubbles::MessageBubble>> {
        dismiss_bubble_owned_at(path, id, None)
    }

    pub fn list_bubbles_at(path: &Path) -> io::Result<Vec<bubbles::MessageBubble>> {
        match send_sync(
            path,
            &HudSessionRequest::ListBubbles,
            Duration::from_millis(500),
        )? {
            (HudSessionResponse::Bubbles { bubbles, .. }, _) => Ok(bubbles),
            (other, _) => Err(io::Error::other(format!(
                "unexpected list_bubbles reply: {other:?}"
            ))),
        }
    }

    pub fn submit_bubble_reply_at(
        path: &Path,
        bubble_id: String,
        text: String,
    ) -> io::Result<bubbles::BubbleReply> {
        match send_sync(
            path,
            &HudSessionRequest::SubmitBubbleReply { bubble_id, text },
            Duration::from_millis(500),
        )? {
            (
                HudSessionResponse::BubbleReply {
                    reply: Some(reply), ..
                },
                _,
            ) => Ok(reply),
            (HudSessionResponse::Error { message }, _) => {
                Err(io::Error::new(io::ErrorKind::InvalidInput, message))
            }
            (other, _) => Err(io::Error::other(format!(
                "unexpected submit_bubble_reply reply: {other:?}"
            ))),
        }
    }

    pub async fn wait_bubble_reply_at(
        path: &Path,
        owner_id: String,
        bubble_id: String,
        timeout: Duration,
    ) -> io::Result<(Option<bubbles::BubbleReply>, bool)> {
        let timeout_ms = timeout.as_millis().clamp(10, 600_000) as u64;
        let ipc_timeout = Duration::from_millis(timeout_ms + 2_000);
        match send_async(
            path,
            &HudSessionRequest::WaitBubbleReply {
                owner_id,
                bubble_id,
                timeout_ms,
            },
            ipc_timeout,
        )
        .await?
        {
            HudSessionResponse::BubbleReply { reply, timed_out } => Ok((reply, timed_out)),
            HudSessionResponse::Error { message } => Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                message,
            )),
            other => Err(io::Error::other(format!(
                "unexpected wait_bubble_reply reply: {other:?}"
            ))),
        }
    }

    pub fn take_bubble_replies_at(
        path: &Path,
        owner_id: String,
        bubble_id: Option<String>,
    ) -> io::Result<Vec<bubbles::BubbleReply>> {
        match send_sync(
            path,
            &HudSessionRequest::TakeBubbleReplies {
                owner_id,
                bubble_id,
            },
            Duration::from_millis(500),
        )? {
            (HudSessionResponse::BubbleReplies { replies }, _) => Ok(replies),
            (other, _) => Err(io::Error::other(format!(
                "unexpected take_bubble_replies reply: {other:?}"
            ))),
        }
    }

    pub fn set_owner_status_at(
        path: &Path,
        owner_id: String,
        status: bubbles::BubbleAgentStatus,
    ) -> io::Result<Vec<bubbles::MessageBubble>> {
        match send_sync(
            path,
            &HudSessionRequest::SetOwnerStatus { owner_id, status },
            Duration::from_millis(400),
        )? {
            (HudSessionResponse::Bubbles { bubbles, .. }, _) => Ok(bubbles),
            (other, _) => Err(io::Error::other(format!(
                "unexpected set_owner_status reply: {other:?}"
            ))),
        }
    }

    pub fn set_paused_at(
        path: &Path,
        paused: bool,
        reason: Option<String>,
    ) -> io::Result<HudSessionStatus> {
        match send_sync(
            path,
            &HudSessionRequest::SetPaused { paused, reason },
            Duration::from_millis(300),
        )? {
            (HudSessionResponse::Status(s), _) => {
                register_canvas(&s);
                Ok(s)
            }
            (other, _) => Err(io::Error::other(format!(
                "unexpected set_paused reply: {other:?}"
            ))),
        }
    }

    pub fn set_progress_at(
        path: &Path,
        step: Option<String>,
        progress: Option<TaskProgress>,
        done: bool,
    ) -> io::Result<HudSessionStatus> {
        match send_sync(
            path,
            &HudSessionRequest::SetProgress {
                step,
                progress,
                done,
            },
            Duration::from_millis(500),
        )? {
            (HudSessionResponse::Status(s), _) => {
                register_canvas(&s);
                Ok(s)
            }
            (other, _) => Err(io::Error::other(format!(
                "unexpected set_progress reply: {other:?}"
            ))),
        }
    }

    pub fn emit_cue_at(path: &Path, cue: HudSessionCue) -> io::Result<HudSessionStatus> {
        match send_sync(
            path,
            &HudSessionRequest::EmitCue { cue },
            Duration::from_millis(120),
        )? {
            (HudSessionResponse::Status(s), _) => {
                register_canvas(&s);
                Ok(s)
            }
            (other, _) => Err(io::Error::other(format!(
                "unexpected emit_cue reply: {other:?}"
            ))),
        }
    }

    pub fn capture_at(
        path: &Path,
        display_id: u32,
        bounds: Rect,
        target_size: Option<(u32, u32)>,
    ) -> Option<(RgbaImage, bool, u64)> {
        let (resp, payload) = send_sync(
            path,
            &HudSessionRequest::Capture {
                display_id,
                bounds,
                target_size,
            },
            Duration::from_millis(2200),
        )
        .ok()?;
        match (resp, payload) {
            (
                HudSessionResponse::Captured {
                    width,
                    height,
                    warm,
                    elapsed_ms,
                },
                Some(raw),
            ) => RgbaImage::from_raw(width, height, raw).map(|img| (img, warm, elapsed_ms)),
            _ => None,
        }
    }

    pub fn revoke_at(path: &Path) -> io::Result<bool> {
        clear_canvas();
        match send_sync(path, &HudSessionRequest::Revoke, Duration::from_millis(800)) {
            Ok((HudSessionResponse::Revoked, _)) => Ok(true),
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                ) =>
            {
                Ok(false)
            }
            Ok((other, _)) => Err(io::Error::other(format!(
                "unexpected revoke reply: {other:?}"
            ))),
            Err(e) => Err(e),
        }
    }

    fn register_canvas(status: &HudSessionStatus) {
        #[cfg(target_os = "macos")]
        crate::desktop::macos::set_resident_hud_canvas(status.pid, status.hud_window_ids[0]);
        #[cfg(not(target_os = "macos"))]
        let _ = status;
    }

    fn clear_canvas() {
        #[cfg(target_os = "macos")]
        crate::desktop::macos::clear_resident_hud_canvas();
    }

    /// Ensure the resident `hud-session` process is running and return its status.
    /// Returns `None` when disabled (e.g. headless mode, tests without `DESKDIVE_HUD_SOCKET`,
    /// or `DESKDIVE_DISABLE_HUD_SESSION=1`).
    /// Check pin compatibility against an already-running resident `hud-session`.
    /// Returns `Err` if this process is pinned and the resident is unpinned or has
    /// a different pin set.
    pub fn verify_attach_compatibility() -> Result<(), String> {
        if std::env::var_os(DISABLE_HUD_SESSION_ENV).is_some_and(|v| v == "1" || v == "true") {
            return Ok(());
        }
        let Ok(path) = default_socket_path() else {
            return Ok(());
        };
        if let Ok(status) = ping_at(&path) {
            let local_pin = crate::control::pin::active_summary();
            crate::control::pin::check_pin_compatibility(local_pin.as_ref(), status.pin.as_ref())?;
        }
        Ok(())
    }

    /// Stage a dedicated copy of the binary for `hud-session` so macOS `replayd`
    /// (`uniqueClientIdentifierWithPID: using identifier from executablePath`)
    /// never collides with `deskdive mcp` or CLI processes and drops XPC connections.
    fn hud_session_executable(exe: &Path, socket_path: &Path) -> PathBuf {
        #[cfg(target_os = "macos")]
        {
            if let Some(dir) = socket_path.parent() {
                let staged = dir.join("deskdive-hud");
                let needs_copy = match (std::fs::metadata(exe), std::fs::metadata(&staged)) {
                    (Ok(src), Ok(dst)) => {
                        let newer = match (src.modified(), dst.modified()) {
                            (Ok(sm), Ok(dm)) => sm > dm,
                            _ => true,
                        };
                        src.len() != dst.len() || newer
                    }
                    (Ok(_), Err(_)) => true,
                    _ => false,
                };
                if !needs_copy {
                    return staged;
                }
                let _ = ensure_parent_dir(&staged);
                let tmp = dir.join(format!("deskdive-hud.tmp.{}", std::process::id()));
                if std::fs::copy(exe, &tmp).is_ok() {
                    let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755));
                    if std::fs::rename(&tmp, &staged).is_ok() {
                        return staged;
                    }
                    let _ = std::fs::remove_file(&tmp);
                }
            }
        }
        let _ = socket_path;
        exe.to_path_buf()
    }

    pub fn ensure_running() -> Option<HudSessionStatus> {
        if std::env::var_os(DISABLE_HUD_SESSION_ENV).is_some_and(|v| v == "1" || v == "true") {
            return None;
        }
        let path = default_socket_path().ok()?;
        let local_pin = crate::control::pin::active_summary();
        if let Ok(status) = ping_at(&path) {
            if crate::control::pin::check_pin_compatibility(local_pin.as_ref(), status.pin.as_ref())
                .is_err()
            {
                return None;
            }
            register_canvas(&status);
            return Some(status);
        }
        // In test binaries, never spawn a real GUI subprocess unless an explicit socket is already serving.
        if cfg!(test) {
            return None;
        }
        let exe = std::env::current_exe().ok()?;
        let hud_exe = hud_session_executable(&exe, &path);
        let mut cmd = std::process::Command::new(hud_exe);
        if let Some(pin) = crate::control::pin::active() {
            let pids = pin
                .procs()
                .iter()
                .map(|p| p.pid.to_string())
                .collect::<Vec<_>>()
                .join(",");
            if !pids.is_empty() {
                cmd.args(["--allow-pid", &pids]);
            }
        }
        cmd.args(["hud-session", "run"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            // SAFETY: setsid() is async-signal-safe and detaches the resident HUD host
            // so it outlives short-lived MCP/CLI parents.
            unsafe {
                cmd.pre_exec(|| {
                    if libc::setsid() == -1 {
                        return Err(io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
        }
        cmd.spawn().ok()?;
        let deadline = Instant::now() + Duration::from_millis(1500);
        while Instant::now() < deadline {
            if let Ok(status) = ping_at(&path) {
                register_canvas(&status);
                return Some(status);
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        None
    }

    pub fn try_capture_default(
        display_id: u32,
        bounds: Rect,
        target_size: Option<(u32, u32)>,
    ) -> Option<(RgbaImage, bool, u64)> {
        if std::env::var_os(DISABLE_HUD_SESSION_ENV).is_some_and(|v| v == "1" || v == "true") {
            return None;
        }
        let path = default_socket_path().ok()?;
        if !path.exists() {
            if cfg!(test) {
                return None;
            }
            ensure_running()?;
        }
        capture_at(&path, display_id, bounds, target_size)
    }

    pub fn notify_activity_default(
        active: bool,
        action: Option<String>,
    ) -> Option<HudSessionStatus> {
        if !is_socket_available() {
            return None;
        }
        let path = default_socket_path().ok()?;
        set_activity_at(&path, active, action).ok()
    }

    pub fn notify_agent_note_default(note: Option<surfaces::AgentNote>) -> bool {
        if !is_socket_available() {
            return false;
        }
        default_socket_path()
            .ok()
            .and_then(|p| set_agent_note_at(&p, note).ok())
            .is_some()
    }

    pub fn notify_window_attention_default(attention: Option<surfaces::WindowAttention>) -> bool {
        if !is_socket_available() {
            return false;
        }
        default_socket_path()
            .ok()
            .and_then(|p| set_window_attention_at(&p, attention).ok())
            .is_some()
    }

    pub fn notify_model_default(model: Option<String>) -> bool {
        if !is_socket_available() {
            return false;
        }
        default_socket_path()
            .ok()
            .and_then(|p| set_model_at(&p, model).ok())
            .is_some()
    }

    pub fn push_bubble_spec_default(
        spec: bubbles::BubblePushSpec,
    ) -> Option<(Option<String>, Vec<bubbles::MessageBubble>)> {
        if !is_socket_available() {
            return None;
        }
        let path = default_socket_path().ok()?;
        push_bubble_spec_at(&path, spec).ok()
    }

    pub fn push_bubble_default(
        id: Option<String>,
        title: Option<String>,
        body: String,
        tone: bubbles::BubbleTone,
    ) -> Option<Vec<bubbles::MessageBubble>> {
        push_bubble_spec_default(bubbles::BubblePushSpec {
            id,
            title,
            body,
            tone,
            ..Default::default()
        })
        .map(|(_, list)| list)
    }

    pub fn dismiss_bubble_owned_default(
        id: Option<String>,
        owner_id: Option<String>,
    ) -> Option<Result<Vec<bubbles::MessageBubble>, String>> {
        if !is_socket_available() {
            return None;
        }
        let path = default_socket_path().ok()?;
        match dismiss_bubble_owned_at(&path, id, owner_id) {
            Ok(list) => Some(Ok(list)),
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied => Some(Err(e.to_string())),
            Err(_) => None,
        }
    }

    pub fn dismiss_bubble_default(id: Option<String>) -> Option<Vec<bubbles::MessageBubble>> {
        dismiss_bubble_owned_default(id, None).and_then(Result::ok)
    }

    pub fn list_bubbles_default() -> Option<Vec<bubbles::MessageBubble>> {
        if !is_socket_available() {
            return None;
        }
        let path = default_socket_path().ok()?;
        list_bubbles_at(&path).ok()
    }

    pub async fn wait_bubble_reply_default(
        owner_id: String,
        bubble_id: String,
        timeout: Duration,
    ) -> Option<Result<(Option<bubbles::BubbleReply>, bool), String>> {
        if !is_socket_available() {
            return None;
        }
        let path = default_socket_path().ok()?;
        match wait_bubble_reply_at(&path, owner_id, bubble_id, timeout).await {
            Ok(pair) => Some(Ok(pair)),
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied => Some(Err(e.to_string())),
            Err(_) => None,
        }
    }

    pub fn take_bubble_replies_default(
        owner_id: String,
        bubble_id: Option<String>,
    ) -> Option<Vec<bubbles::BubbleReply>> {
        if !is_socket_available() {
            return None;
        }
        let path = default_socket_path().ok()?;
        take_bubble_replies_at(&path, owner_id, bubble_id).ok()
    }

    pub fn set_owner_status_default(
        owner_id: String,
        status: bubbles::BubbleAgentStatus,
    ) -> bool {
        if !is_socket_available() {
            return false;
        }
        default_socket_path()
            .ok()
            .and_then(|p| set_owner_status_at(&p, owner_id, status).ok())
            .is_some()
    }

    pub fn notify_paused_default(paused: bool, reason: Option<String>) -> bool {
        if !is_socket_available() {
            return false;
        }
        default_socket_path()
            .ok()
            .and_then(|p| set_paused_at(&p, paused, reason).ok())
            .is_some()
    }

    pub fn notify_progress_default(
        step: Option<String>,
        progress: Option<TaskProgress>,
        done: bool,
    ) -> Option<HudSessionStatus> {
        if !is_socket_available() {
            return None;
        }
        let path = default_socket_path().ok()?;
        set_progress_at(&path, step, progress, done).ok()
    }

    /// Fast check for whether a resident `hud-session` socket is currently available.
    pub fn is_socket_available() -> bool {
        if std::env::var_os(DISABLE_HUD_SESSION_ENV).is_some_and(|v| v == "1" || v == "true") {
            return false;
        }
        if cfg!(test) && std::env::var_os(HUD_SOCKET_ENV).is_none() {
            return false;
        }
        default_socket_path().is_ok_and(|p| p.exists())
    }

    /// Queue a visual cue (`Target`, `Pointer`, `Click`, `Drag`, `ActionFinished`) for the
    /// resident `hud-session` host on a dedicated ordered background thread so pointer glides
    /// and clicks are never blocked by IPC round-trips.
    pub fn emit_cue_default(cue: HudSessionCue) -> bool {
        if !is_socket_available() {
            return false;
        }
        static SENDER: std::sync::OnceLock<std::sync::mpsc::SyncSender<HudSessionCue>> =
            std::sync::OnceLock::new();
        let tx = SENDER.get_or_init(|| {
            let (tx, rx) = std::sync::mpsc::sync_channel::<HudSessionCue>(128);
            let _ = std::thread::Builder::new()
                .name("deskdive-hud-cue".into())
                .spawn(move || {
                    while let Ok(cue) = rx.recv() {
                        if let Ok(path) = default_socket_path()
                            && path.exists()
                        {
                            let _ = emit_cue_at(&path, cue);
                        }
                    }
                });
            tx
        });
        tx.try_send(cue).is_ok()
    }

    pub fn revoke_default() -> io::Result<bool> {
        let path = default_socket_path()?;
        revoke_at(&path)
    }

    pub fn status_default() -> io::Result<Option<HudSessionStatus>> {
        let path = default_socket_path()?;
        match ping_at(&path) {
            Ok(s) => Ok(Some(s)),
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                ) =>
            {
                Ok(None)
            }
            Err(e) => Err(e),
        }
    }
}

#[cfg(unix)]
pub use unix_impl::*;

#[cfg(not(unix))]
mod fallback_impl {
    use super::*;

    pub fn verify_attach_compatibility() -> Result<(), String> {
        Ok(())
    }

    pub fn ensure_running() -> Option<HudSessionStatus> {
        None
    }
    pub fn try_capture_default(
        _display_id: u32,
        _bounds: Rect,
        _target_size: Option<(u32, u32)>,
    ) -> Option<(RgbaImage, bool, u64)> {
        None
    }
    pub fn notify_activity_default(
        _active: bool,
        _action: Option<String>,
    ) -> Option<HudSessionStatus> {
        None
    }
    pub fn notify_agent_note_default(_note: Option<surfaces::AgentNote>) -> bool {
        false
    }
    pub fn notify_window_attention_default(_attention: Option<surfaces::WindowAttention>) -> bool {
        false
    }
    pub fn notify_model_default(_model: Option<String>) -> bool {
        false
    }
    pub fn push_bubble_spec_default(
        _spec: bubbles::BubblePushSpec,
    ) -> Option<(Option<String>, Vec<bubbles::MessageBubble>)> {
        None
    }
    pub fn push_bubble_default(
        _id: Option<String>,
        _title: Option<String>,
        _body: String,
        _tone: bubbles::BubbleTone,
    ) -> Option<Vec<bubbles::MessageBubble>> {
        None
    }
    pub fn dismiss_bubble_owned_default(
        _id: Option<String>,
        _owner_id: Option<String>,
    ) -> Option<Result<Vec<bubbles::MessageBubble>, String>> {
        None
    }
    pub fn dismiss_bubble_default(_id: Option<String>) -> Option<Vec<bubbles::MessageBubble>> {
        None
    }
    pub fn list_bubbles_default() -> Option<Vec<bubbles::MessageBubble>> {
        None
    }
    pub async fn wait_bubble_reply_default(
        _owner_id: String,
        _bubble_id: String,
        _timeout: Duration,
    ) -> Option<Result<(Option<bubbles::BubbleReply>, bool), String>> {
        None
    }
    pub fn take_bubble_replies_default(
        _owner_id: String,
        _bubble_id: Option<String>,
    ) -> Option<Vec<bubbles::BubbleReply>> {
        None
    }
    pub fn set_owner_status_default(
        _owner_id: String,
        _status: bubbles::BubbleAgentStatus,
    ) -> bool {
        false
    }
    pub fn notify_paused_default(_paused: bool, _reason: Option<String>) -> bool {
        false
    }
    pub fn notify_progress_default(
        _step: Option<String>,
        _progress: Option<TaskProgress>,
        _done: bool,
    ) -> Option<HudSessionStatus> {
        None
    }
    pub fn is_socket_available() -> bool {
        false
    }
    pub fn emit_cue_default(_cue: HudSessionCue) -> bool {
        false
    }
    pub fn revoke_default() -> io::Result<bool> {
        Ok(false)
    }
    pub fn status_default() -> io::Result<Option<HudSessionStatus>> {
        Ok(None)
    }
}

#[cfg(not(unix))]
pub use fallback_impl::*;

/// Returns true when a Quick Panel action should cleanly stop and dismiss `hud-session`.
pub fn panel_action_revokes_session(action: &crate::overlay::PanelAction) -> bool {
    matches!(
        action,
        crate::overlay::PanelAction::Quit | crate::overlay::PanelAction::Stop
    )
}

/// Apply one Quick Panel action against the live `hud-session` overlay and `QuickPanel` model.
/// Returns `true` if `hud-session` should shut down (`Quit` / `Stop`).
pub fn apply_hud_session_panel_action(
    overlay: &dyn crate::overlay::Overlay,
    panel: &mut crate::overlay::panel::QuickPanel,
    socket_path: Option<&Path>,
    action: crate::overlay::PanelAction,
) -> bool {
    use crate::control::SessionState;
    use crate::overlay::PanelAction::*;
    if panel_action_revokes_session(&action) {
        return true;
    }
    match action {
        TogglePanel => {
            overlay.toggle_quick_panel();
            return false;
        }
        SetMode(mode) => {
            panel.settings.mode = mode;
        }
        SetPacing(pacing) => {
            panel.settings.pacing = pacing;
        }
        SetLocale(locale) => {
            panel.settings.locale = locale;
            overlay.set_locale(locale);
        }
        SetHudStyle(style) => {
            panel.settings.hud_style = style;
            overlay.set_hud_style(style);
        }
        SetHudAnchor(anchor) => {
            panel.settings.hud_anchor = anchor;
            overlay.set_hud_anchor(anchor);
        }
        SelectSkin(skin) => {
            panel.settings.skin = skin.clone();
            overlay.set_skin(skin);
        }
        ToggleMute => {
            panel.settings.muted = !panel.settings.muted;
        }
        Pause => {
            panel.session_state = Some(SessionState::Paused);
            #[cfg(unix)]
            if let Some(sock) = socket_path {
                let _ = set_paused_at(sock, true, Some("Paused · You have control".into()));
            }
        }
        Resume => {
            panel.session_state = Some(SessionState::Ready);
            #[cfg(unix)]
            if let Some(sock) = socket_path {
                let _ = set_paused_at(sock, false, None);
            }
        }
        ResetSession => {
            panel.session_state = Some(SessionState::Ready);
            #[cfg(unix)]
            if let Some(sock) = socket_path {
                let _ = set_paused_at(sock, false, None);
                let _ = set_progress_at(sock, None, None, true);
                let _ = dismiss_bubble_at(sock, None);
                let _ = set_window_attention_at(sock, None);
            }
        }
        OpenConsole | StartRecording | StopRecording | ShowAgentPermission
        | ReplayHistory { .. } => {
            return false;
        }
        Quit | Stop => return true,
    }
    overlay.set_quick_panel(panel.clone());
    false
}

/// Watch both overlay events (`StopClicked`) and all Quick Panel actions (`Quit`, `Stop`,
/// picker selections, `Pause`/`Resume`, `ToggleMute`, `ResetSession`, etc.), applying local
/// state updates immediately and signaling `revoke_tx` on `Quit`/`Stop`.
pub fn spawn_overlay_action_watcher(
    overlay: Arc<dyn crate::overlay::Overlay>,
    mut initial_panel: crate::overlay::panel::QuickPanel,
    socket_path: Option<PathBuf>,
    revoke_tx: tokio::sync::watch::Sender<bool>,
) -> tokio::task::JoinHandle<()> {
    use futures::StreamExt;
    overlay.set_quick_panel(initial_panel.clone());
    let mut events = overlay.events().fuse();
    let mut panel_actions = overlay.panel_actions().fuse();
    tokio::spawn(async move {
        loop {
            tokio::select! {
                Some(item) = events.next() => {
                    if matches!(item, Ok(crate::overlay::OverlayEvent::StopClicked)) {
                        let _ = revoke_tx.send(true);
                        break;
                    }
                }
                Some(action) = panel_actions.next() => {
                    if apply_hud_session_panel_action(
                        overlay.as_ref(),
                        &mut initial_panel,
                        socket_path.as_deref(),
                        action,
                    ) {
                        let _ = revoke_tx.send(true);
                        break;
                    }
                }
                else => break,
            }
        }
    })
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::sync::Mutex as StdMutex;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    struct FakeHudHost {
        statuses: StdMutex<Vec<String>>,
        progress_updates: StdMutex<Vec<(bool, String, Option<(u16, u16)>)>>,
        notes: StdMutex<Vec<Option<surfaces::AgentNote>>>,
        attentions: StdMutex<Vec<Option<surfaces::WindowAttention>>>,
        models: StdMutex<Vec<Option<String>>>,
        bubble_snapshots: StdMutex<Vec<Vec<bubbles::MessageBubble>>>,
        reply_cb: StdMutex<Option<Arc<dyn Fn(String, String) + Send + Sync>>>,
        cues: StdMutex<Vec<HudSessionCue>>,
        dismissed: AtomicBool,
        stream_stopped: AtomicBool,
        captures: AtomicUsize,
        window_ids: [u32; 3],
    }

    impl FakeHudHost {
        fn new() -> Self {
            Self {
                statuses: StdMutex::new(Vec::new()),
                progress_updates: StdMutex::new(Vec::new()),
                notes: StdMutex::new(Vec::new()),
                attentions: StdMutex::new(Vec::new()),
                models: StdMutex::new(Vec::new()),
                bubble_snapshots: StdMutex::new(Vec::new()),
                reply_cb: StdMutex::new(None),
                cues: StdMutex::new(Vec::new()),
                dismissed: AtomicBool::new(false),
                stream_stopped: AtomicBool::new(false),
                captures: AtomicUsize::new(0),
                window_ids: [7001, 7002, 0],
            }
        }
    }

    impl HudSessionHost for FakeHudHost {
        fn show_status(&self, active: bool, text: String, progress: Option<(u16, u16)>) {
            self.statuses.lock().unwrap().push(text.clone());
            self.progress_updates
                .lock()
                .unwrap()
                .push((active, text, progress));
        }
        fn set_paused(&self, _paused: bool, text: String, progress: Option<(u16, u16)>) {
            self.statuses.lock().unwrap().push(text.clone());
            self.progress_updates
                .lock()
                .unwrap()
                .push((false, text, progress));
        }
        fn set_agent_note(&self, note: Option<surfaces::AgentNote>) {
            self.notes.lock().unwrap().push(note);
        }
        fn set_window_attention(&self, attention: Option<surfaces::WindowAttention>) {
            self.attentions.lock().unwrap().push(attention);
        }
        fn set_active_model(&self, model: Option<String>) {
            self.models.lock().unwrap().push(model);
        }
        fn sync_bubbles(&self, bubbles: &[bubbles::MessageBubble]) {
            self.bubble_snapshots.lock().unwrap().push(bubbles.to_vec());
        }
        fn bind_bubble_reply(&self, cb: Arc<dyn Fn(String, String) + Send + Sync>) {
            *self.reply_cb.lock().unwrap() = Some(cb);
        }
        fn emit_cue(&self, cue: HudSessionCue) {
            self.cues.lock().unwrap().push(cue);
        }
        fn dismiss(&self) {
            self.dismissed.store(true, Ordering::SeqCst);
        }
        fn hud_window_ids(&self) -> [u32; 3] {
            self.window_ids
        }
        fn capture(
            &self,
            _display_id: u32,
            bounds: Rect,
            target_size: Option<(u32, u32)>,
        ) -> Result<(RgbaImage, bool), String> {
            let n = self.captures.fetch_add(1, Ordering::SeqCst);
            let (w, h) = target_size.unwrap_or((bounds.width, bounds.height));
            let mut img = RgbaImage::new(w, h);
            for p in img.pixels_mut() {
                *p = image::Rgba([16, 185, 129, 255]);
            }
            Ok((img, n > 0))
        }
        fn stop_stream(&self) {
            self.stream_stopped.store(true, Ordering::SeqCst);
        }
    }

    fn temp_sock(tag: &str) -> (PathBuf, PathBuf) {
        static SEQ: AtomicUsize = AtomicUsize::new(0);
        let dir = PathBuf::from(format!(
            "/tmp/dd-hud-{tag}-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let sock = dir.join("h.sock");
        (dir, sock)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn resident_hud_session_lifecycle_idle_readout_warm_capture_and_revoke() {
        let (dir, sock) = temp_sock("lifecycle");
        let host = Arc::new(FakeHudHost::new());
        let (_revoke_tx, revoke_rx) = tokio::sync::watch::channel(false);

        let server = tokio::spawn(serve_on_socket(sock.clone(), host.clone(), revoke_rx));

        // Wait until socket binds.
        for _ in 0..40 {
            if ping_at(&sock).is_ok() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }

        // 1. Ping works and runtime.lock is never created or held.
        let status = ping_at(&sock).expect("ping resident");
        assert!(status.armed);
        assert!(!status.active);
        assert_eq!(status.hud_window_ids, [7001, 7002, 0]);
        assert!(!dir.join("runtime.lock").exists());

        // 2. Active -> Idle updates HUD status text with relative age.
        let active = set_activity_at(&sock, true, Some("click".into())).expect("set active");
        assert!(active.active);
        let idle = set_activity_at(&sock, false, Some("click".into())).expect("set idle");
        assert!(!idle.active);
        assert_eq!(idle.last_action.as_deref(), Some("click"));

        // Wait ~1.1s for the 1s idle ticker to advance the relative timestamp.
        tokio::time::sleep(Duration::from_millis(1150)).await;
        {
            let statuses = host.statuses.lock().unwrap();
            assert!(statuses.iter().any(|s| s == "Ready"));
            assert!(statuses.iter().any(|s| s == "Working · Clicking…"));
            assert!(
                statuses.iter().any(|s| s == "Working…"),
                "expected active-hold readout between tool calls, got {statuses:?}"
            );
        }

        // 3. Cold vs warm capture over Unix socket preserves pixels and reports warm=true on 2nd call.
        let bounds = Rect {
            x: 0,
            y: 0,
            width: 32,
            height: 24,
        };
        let (img1, warm1, _) = capture_at(&sock, 1, bounds, Some((16, 12))).expect("cold capture");
        assert!(!warm1);
        assert_eq!(img1.dimensions(), (16, 12));
        assert_eq!(img1.get_pixel(0, 0).0, [16, 185, 129, 255]);

        let (img2, warm2, _) = capture_at(&sock, 1, bounds, Some((16, 12))).expect("warm capture");
        assert!(warm2);
        assert_eq!(img2.dimensions(), (16, 12));

        // 3b. Visual click/pointer cues forward in FIFO order over the socket.
        let target_cue = HudSessionCue::Target {
            point: (320, 180),
            bounds: Some(Rect {
                x: 296,
                y: 164,
                width: 48,
                height: 32,
            }),
        };
        let ptr_cue = HudSessionCue::Pointer { at: (300, 170) };
        let click_cue = HudSessionCue::Click { at: (320, 180) };
        emit_cue_at(&sock, target_cue.clone()).expect("emit target");
        emit_cue_at(&sock, ptr_cue.clone()).expect("emit pointer");
        emit_cue_at(&sock, click_cue.clone()).expect("emit click");
        {
            let cues = host.cues.lock().unwrap();
            assert_eq!(cues.as_slice(), &[target_cue, ptr_cue, click_cue]);
        }

        // 4. Revoke dismisses HUD, stops stream, removes socket, and exits server cleanly.
        assert!(revoke_at(&sock).expect("revoke"));
        server.await.expect("server join").expect("server ok");
        assert!(host.dismissed.load(Ordering::SeqCst));
        assert!(host.stream_stopped.load(Ordering::SeqCst));
        assert!(!sock.exists());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn hud_stop_button_revokes_resident_session_and_dismisses_hud() {
        let (dir, sock) = temp_sock("hud-stop");
        let host = Arc::new(FakeHudHost::new());
        let (revoke_tx, revoke_rx) = tokio::sync::watch::channel(false);

        let server = tokio::spawn(serve_on_socket(sock.clone(), host.clone(), revoke_rx));
        for _ in 0..40 {
            if ping_at(&sock).is_ok() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }

        // Simulate user clicking Stop / Revoke on the persistent HUD.
        let _ = revoke_tx.send(true);
        server.await.expect("server join").expect("server ok");
        assert!(host.dismissed.load(Ordering::SeqCst));
        assert!(host.stream_stopped.load(Ordering::SeqCst));
        assert!(!sock.exists());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn progress_step_renders_fraction_ring_and_done_clears_back_to_ready() {
        let (dir, sock) = temp_sock("progress");
        let host = Arc::new(FakeHudHost::new());
        let (_revoke_tx, revoke_rx) = tokio::sync::watch::channel(false);

        let server = tokio::spawn(serve_on_socket(sock.clone(), host.clone(), revoke_rx));
        for _ in 0..40 {
            if ping_at(&sock).is_ok() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }

        let st = set_progress_at(
            &sock,
            Some("Opening Tuile in Spotlight".into()),
            Some(TaskProgress {
                current: 2,
                total: 4,
            }),
            false,
        )
        .expect("set progress");
        assert_eq!(
            st.progress,
            Some(TaskProgress {
                current: 2,
                total: 4,
            })
        );
        assert_eq!(st.step.as_deref(), Some("Opening Tuile in Spotlight"));

        // While an action runs mid-step, keep the n/x prefix and combine step + verb.
        let _ = set_activity_at(&sock, true, Some("click".into())).expect("active click");
        let _ = set_activity_at(&sock, false, Some("click".into())).expect("idle click");

        // Pausing keeps the progress fraction while switching to amber paused copy.
        let _ = set_paused_at(&sock, true, None).expect("pause");
        let _ = set_paused_at(&sock, false, None).expect("resume");

        // Marking done clears progress + step and settles back to Ready.
        let done = set_progress_at(&sock, None, None, true).expect("done");
        assert_eq!(done.progress, None);
        assert_eq!(done.step, None);

        {
            let updates = host.progress_updates.lock().unwrap();
            assert!(
                updates.iter().any(|(active, text, prog)| {
                    *active && text == "2/4 · Opening Tuile in Spotlight…" && *prog == Some((2, 4))
                }),
                "expected active step progress update, got {updates:?}"
            );
            assert!(
                updates.iter().any(|(active, text, prog)| {
                    *active
                        && text == "2/4 · Opening Tuile in Spotlight · Clicking…"
                        && *prog == Some((2, 4))
                }),
                "expected combined step+action update, got {updates:?}"
            );
            assert!(
                updates.iter().any(|(_, text, prog)| {
                    text == "2/4 · Paused · You have control" && *prog == Some((2, 4))
                }),
                "expected paused progress update, got {updates:?}"
            );
            let last = updates.last().expect("final update");
            assert!(!last.0, "done should settle pill to Ready: {last:?}");
            assert!(last.1.starts_with("Ready"), "done should show Ready: {last:?}");
            assert_eq!(last.2, None, "done should clear progress ring: {last:?}");
        }

        assert!(revoke_at(&sock).expect("revoke"));
        server.await.expect("server join").expect("server ok");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn window_attention_and_dismissible_bubbles_roundtrip_over_hud_session() {
        let (dir, sock) = temp_sock("attention-bubbles");
        let host = Arc::new(FakeHudHost::new());
        let (_tx, rx) = tokio::sync::watch::channel(false);
        let server = tokio::spawn(serve_on_socket(sock.clone(), host.clone(), rx));

        for _ in 0..40 {
            if ping_at(&sock).is_ok() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }

        let attention = surfaces::WindowAttention {
            bounds: Rect {
                x: 200,
                y: 120,
                width: 900,
                height: 640,
            },
            app: Some("Mail".into()),
            label: Some("Needs you in Mail".into()),
        };
        set_window_attention_at(&sock, Some(attention.clone())).expect("show attention");
        set_window_attention_at(&sock, None).expect("clear attention");
        {
            let recorded = host.attentions.lock().unwrap();
            assert_eq!(recorded.as_slice(), &[Some(attention), None]);
        }

        let b1 = push_bubble_at(
            &sock,
            Some("mail-1".into()),
            Some("Mail".into()),
            "Please confirm the sign-in dialog.".into(),
            bubbles::BubbleTone::Attention,
        )
        .expect("push bubble 1");
        assert_eq!(b1.len(), 1);
        assert_eq!(b1[0].id, "mail-1");

        let b2 = push_bubble_at(
            &sock,
            None,
            Some("Tuile".into()),
            "Checked TLE-4586: Hand off is in composer.".into(),
            bubbles::BubbleTone::Info,
        )
        .expect("push bubble 2");
        assert_eq!(b2.len(), 2);

        let listed = list_bubbles_at(&sock).expect("list bubbles");
        assert_eq!(listed.len(), 2);

        let after_one = dismiss_bubble_at(&sock, Some("mail-1".into())).expect("dismiss one");
        assert_eq!(after_one.len(), 1);
        assert_eq!(after_one[0].title.as_deref(), Some("Tuile"));

        let after_all = dismiss_bubble_at(&sock, None).expect("dismiss all");
        assert!(after_all.is_empty());

        let with_model = set_model_at(&sock, Some("Gemini Neon High · Antigravity".into()))
            .expect("set model");
        assert_eq!(
            with_model.active_model.as_deref(),
            Some("Gemini Neon High · Antigravity")
        );
        assert_eq!(
            host.models.lock().unwrap().as_slice(),
            &[Some("Gemini Neon High · Antigravity".to_owned())]
        );
        assert_eq!(
            format_active_model(Some("Gemini Neon High"), Some("Antigravity")).as_deref(),
            Some("Gemini Neon High · Antigravity")
        );
        assert_eq!(
            format_active_model(None, Some("Antigravity")).as_deref(),
            Some("Antigravity")
        );

        assert!(revoke_at(&sock).expect("revoke"));
        server.await.expect("server join").expect("server ok");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn multi_agent_concurrent_bubbles_owner_isolation_and_reply_routing() {
        let (dir, sock) = temp_sock("multi-agent-replies");
        let host = Arc::new(FakeHudHost::new());
        let (_tx, rx) = tokio::sync::watch::channel(false);
        let server = tokio::spawn(serve_on_socket(sock.clone(), host.clone(), rx));

        for _ in 0..40 {
            if ping_at(&sock).is_ok() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }

        // 1. Concurrent pushes from 3 agents, with agent-a and agent-b both requesting id="shared".
        let s1 = sock.clone();
        let s2 = sock.clone();
        let s3 = sock.clone();
        let (r_a, r_b, r_c) = tokio::join!(
            tokio::task::spawn_blocking(move || {
                push_bubble_spec_at(
                    &s1,
                    bubbles::BubblePushSpec {
                        id: Some("shared".into()),
                        title: Some("Tuile".into()),
                        body: "Approve merge?".into(),
                        tone: bubbles::BubbleTone::Attention,
                        owner_id: Some("agent-a".into()),
                        agent_label: Some("Gemini Neon High · Antigravity".into()),
                        ..Default::default()
                    },
                )
            }),
            tokio::task::spawn_blocking(move || {
                push_bubble_spec_at(
                    &s2,
                    bubbles::BubblePushSpec {
                        id: Some("shared".into()),
                        title: Some("Mail".into()),
                        body: "Send draft?".into(),
                        tone: bubbles::BubbleTone::Info,
                        owner_id: Some("agent-b".into()),
                        agent_label: Some("GPT-5.4 · Codex".into()),
                        ..Default::default()
                    },
                )
            }),
            tokio::task::spawn_blocking(move || {
                push_bubble_spec_at(
                    &s3,
                    bubbles::BubblePushSpec {
                        id: None,
                        title: Some("Safari".into()),
                        body: "Sign in needed".into(),
                        tone: bubbles::BubbleTone::Urgent,
                        owner_id: Some("agent-c".into()),
                        agent_label: Some("Claude Opus · Claude Code".into()),
                        ..Default::default()
                    },
                )
            }),
        );
        let id_a = r_a.unwrap().unwrap().0.expect("id_a");
        let id_b = r_b.unwrap().unwrap().0.expect("id_b");
        let id_c = r_c.unwrap().unwrap().0.expect("id_c");
        assert_ne!(id_a, id_b, "cross-agent ID collision must be disambiguated");
        assert_ne!(id_a, id_c);
        assert_ne!(id_b, id_c);
        assert_eq!(list_bubbles_at(&sock).unwrap().len(), 3);

        // 2. Owner isolation: agent-b cannot dismiss or wait on agent-a's bubble.
        let cross_dismiss = dismiss_bubble_owned_at(&sock, Some(id_a.clone()), Some("agent-b".into()));
        assert!(cross_dismiss.is_err(), "cross-owner dismiss must fail");
        let cross_wait = wait_bubble_reply_at(
            &sock,
            "agent-b".into(),
            id_a.clone(),
            Duration::from_millis(100),
        )
        .await;
        assert!(cross_wait.is_err(), "cross-owner wait_reply must fail");

        // Owner-scoped clear only deletes agent-b's bubble, leaving agent-a and agent-c untouched.
        let after_clear_b = dismiss_bubble_owned_at(&sock, None, Some("agent-b".into())).unwrap();
        assert_eq!(after_clear_b.len(), 2);
        assert!(after_clear_b.iter().all(|b| b.owner_id.as_deref() != Some("agent-b")));

        // 3. Blocking wait_reply on agent-a wakes immediately via native reply callback;
        // non-waiting agent-c gets its reply queued without leaking to agent-a or agent-b.
        let sock_wait = sock.clone();
        let id_a_wait = id_a.clone();
        let waiter = tokio::spawn(async move {
            wait_bubble_reply_at(
                &sock_wait,
                "agent-a".into(),
                id_a_wait,
                Duration::from_secs(3),
            )
            .await
        });

        // Wait until hud-session flips agent-a's bubble to Waiting.
        for _ in 0..40 {
            let cur = list_bubbles_at(&sock).unwrap();
            if cur
                .iter()
                .any(|b| b.id == id_a && b.status == bubbles::BubbleAgentStatus::Waiting)
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }

        // Fire the exact native UI callback for agent-a and IPC submit for agent-c.
        let native_cb = host.reply_cb.lock().unwrap().clone().expect("reply_cb bound");
        native_cb(id_a.clone(), "ship it!".into());
        let queued_c = submit_bubble_reply_at(&sock, id_c.clone(), "hold on".into()).unwrap();
        assert_eq!(queued_c.delivery.as_deref(), Some("queued"));

        let (reply_a, timed_out) = waiter.await.unwrap().unwrap();
        assert!(!timed_out);
        let reply_a = reply_a.expect("agent-a received live reply");
        assert_eq!(reply_a.text, "ship it!");
        assert_eq!(reply_a.owner_id.as_deref(), Some("agent-a"));
        assert_eq!(reply_a.delivery.as_deref(), Some("delivered_live"));

        // Live-delivered reply must NOT be duplicated in pending_replies.
        assert!(take_bubble_replies_at(&sock, "agent-a".into(), None).unwrap().is_empty());
        assert!(take_bubble_replies_at(&sock, "agent-b".into(), None).unwrap().is_empty());
        let drained_c = take_bubble_replies_at(&sock, "agent-c".into(), None).unwrap();
        assert_eq!(drained_c.len(), 1);
        assert_eq!(drained_c[0].text, "hold on");
        assert!(take_bubble_replies_at(&sock, "agent-c".into(), None).unwrap().is_empty());

        // 4. Generic DESKDIVE_REPLY_HOOK fires asynchronously when agent is idle.
        let hook_out = dir.join("hook-reply.json");
        let hook_cmd = format!("cat > {}", hook_out.display());
        let (hook_bid, _) = push_bubble_spec_at(
            &sock,
            bubbles::BubblePushSpec {
                id: Some("idle-hook".into()),
                title: Some("Idle Agent".into()),
                body: "Finished task".into(),
                owner_id: Some("agent-d".into()),
                agent_label: Some("Worker D".into()),
                reply_hook: Some(hook_cmd),
                ..Default::default()
            },
        )
        .unwrap();
        let hook_bid = hook_bid.unwrap();
        let after_idle =
            set_owner_status_at(&sock, "agent-d".into(), bubbles::BubbleAgentStatus::Idle).unwrap();
        assert!(
            after_idle
                .iter()
                .any(|b| b.id == hook_bid && b.status == bubbles::BubbleAgentStatus::Idle)
        );
        let idle_reply =
            submit_bubble_reply_at(&sock, hook_bid.clone(), "wake up please".into()).unwrap();
        assert_eq!(idle_reply.delivery.as_deref(), Some("idle"));

        let mut hook_json = String::new();
        for _ in 0..40 {
            if let Ok(text) = std::fs::read_to_string(&hook_out)
                && !text.is_empty()
            {
                hook_json = text;
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        let parsed_hook: bubbles::BubbleReply =
            serde_json::from_str(&hook_json).expect("reply hook wrote BubbleReply JSON");
        assert_eq!(parsed_hook.bubble_id, hook_bid);
        assert_eq!(parsed_hook.owner_id.as_deref(), Some("agent-d"));
        assert_eq!(parsed_hook.text, "wake up please");

        assert!(revoke_at(&sock).expect("revoke"));
        server.await.expect("server join").expect("server ok");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn quick_panel_actions_update_live_state_and_quit_or_stop_revokes_hud_session() {
        use crate::control::{ActionPacing, ExecutionMode, SessionState};
        use crate::i18n::Locale;
        use crate::overlay::panel::QuickPanel;
        use crate::overlay::{Overlay, OverlayError, OverlayEvent, PanelAction, PresentationSlot, Scene};
        use tokio::sync::mpsc;

        struct TestPanelOverlay {
            slot: PresentationSlot,
            panel_rx: StdMutex<Option<mpsc::UnboundedReceiver<PanelAction>>>,
            panels: StdMutex<Vec<QuickPanel>>,
            locales: StdMutex<Vec<Locale>>,
        }

        impl Overlay for TestPanelOverlay {
            fn presentation_slot(&self) -> &PresentationSlot {
                &self.slot
            }
            fn set_quick_panel(&self, panel: QuickPanel) {
                self.panels.lock().unwrap().push(panel);
            }
            fn set_locale(&self, locale: Locale) {
                self.locales.lock().unwrap().push(locale);
            }
            fn panel_actions(&self) -> futures::stream::BoxStream<'static, PanelAction> {
                let rx = self.panel_rx.lock().unwrap().take().expect("single subscriber");
                Box::pin(futures::stream::unfold(rx, |mut rx| async move {
                    rx.recv().await.map(|item| (item, rx))
                }))
            }
            fn present(&self, _: Scene) -> futures::future::BoxFuture<'_, Result<(), OverlayError>> {
                Box::pin(async { Ok(()) })
            }
            fn events(
                &self,
            ) -> futures::stream::BoxStream<'static, Result<OverlayEvent, OverlayError>> {
                Box::pin(futures::stream::pending())
            }
            fn hide_for_capture(&self) -> futures::future::BoxFuture<'_, Result<(), OverlayError>> {
                Box::pin(async { Ok(()) })
            }
            fn restore_after_capture(
                &self,
            ) -> futures::future::BoxFuture<'_, Result<(), OverlayError>> {
                Box::pin(async { Ok(()) })
            }
        }

        for exit_action in [PanelAction::Quit, PanelAction::Stop] {
            let (dir, sock) = temp_sock("panel-actions");
            let host = Arc::new(FakeHudHost::new());
            let (panel_tx, panel_rx) = mpsc::unbounded_channel();
            let overlay = Arc::new(TestPanelOverlay {
                slot: PresentationSlot::default(),
                panel_rx: StdMutex::new(Some(panel_rx)),
                panels: StdMutex::new(Vec::new()),
                locales: StdMutex::new(Vec::new()),
            });
            let (revoke_tx, revoke_rx) = tokio::sync::watch::channel(false);
            let watcher = spawn_overlay_action_watcher(
                overlay.clone(),
                QuickPanel::default(),
                Some(sock.clone()),
                revoke_tx,
            );
            let server = tokio::spawn(serve_on_socket(sock.clone(), host.clone(), revoke_rx));

            for _ in 0..40 {
                if ping_at(&sock).is_ok() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(15)).await;
            }

            // Picker choices & toggles update QuickPanel state live without quitting hud-session.
            panel_tx.send(PanelAction::SetMode(ExecutionMode::Guide)).unwrap();
            panel_tx.send(PanelAction::SetPacing(ActionPacing::Fast)).unwrap();
            panel_tx.send(PanelAction::SetLocale(Locale::Es)).unwrap();
            panel_tx.send(PanelAction::ToggleMute).unwrap();
            panel_tx.send(PanelAction::Pause).unwrap();
            panel_tx.send(PanelAction::Resume).unwrap();

            for _ in 0..40 {
                if overlay
                    .panels
                    .lock()
                    .unwrap()
                    .last()
                    .is_some_and(|p| {
                        p.settings.mode == ExecutionMode::Guide
                            && p.settings.pacing == ActionPacing::Fast
                            && p.settings.locale == Locale::Es
                            && p.settings.muted
                            && p.session_state == Some(SessionState::Ready)
                    })
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(15)).await;
            }
            {
                let panels = overlay.panels.lock().unwrap();
                let last = panels.last().expect("updated panel");
                assert_eq!(last.settings.mode, ExecutionMode::Guide);
                assert_eq!(last.settings.pacing, ActionPacing::Fast);
                assert_eq!(last.settings.locale, Locale::Es);
                assert!(last.settings.muted);
                assert!(panels.iter().any(|p| p.session_state == Some(SessionState::Paused)));
                assert_eq!(last.session_state, Some(SessionState::Ready));
                assert_eq!(overlay.locales.lock().unwrap().as_slice(), &[Locale::Es]);
            }
            assert!(ping_at(&sock).is_ok(), "settings actions must not stop hud-session");

            // Quit and Stop cleanly shut down hud-session and remove the socket.
            panel_tx.send(exit_action).unwrap();
            tokio::time::timeout(Duration::from_secs(2), server)
                .await
                .expect("hud-session should exit promptly on panel Quit/Stop")
                .expect("server join")
                .expect("server ok");
            watcher.abort();
            assert!(host.dismissed.load(Ordering::SeqCst));
            assert!(host.stream_stopped.load(Ordering::SeqCst));
            assert!(!sock.exists(), "socket must be removed on Quit/Stop");
            let _ = std::fs::remove_dir_all(&dir);
        }
    }
}
