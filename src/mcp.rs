//! Line-delimited JSON-RPC. Only the transport writes to stdout.
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
};

use base64::{Engine, engine::general_purpose::STANDARD};
use image::{ImageFormat, ImageReader};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};
use thiserror::Error;
use tokio::io::{self, AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::broadcast;
use tokio::time::Instant;

use crate::{
    control::{
        self, Action, ControlError, ControlHandle, ControlStatus, Envelope, HoldSpec, SessionEvent,
        SessionState, StepRef, Update,
    },
    daemon::{DaemonIpc, GrantOwner},
    desktop::{CaptureRequest, CoordinateSpace, DesktopError, ObservationRef, Rect},
    host::{
        ActRequest, AnnotationRequest, Assessment, ClientId, ExternalAction, ExternalReply,
        ExternalRequest, Host, HostCapabilities, HostError, HostObservation, HostOperations,
        IpcHost, LocalHost, ObserveResult, ObserveToken, PostAction, Rejection, RequestId,
        RequestState, ReviewId, SubmissionOutcome, SubmitOptions, SubmitReply,
    },
    overlay::OverlayShape,
    ui_copy::ERR_MCP_BLOCKED,
};

#[derive(Debug, Error)]
pub enum McpError {
    #[error("MCP is unavailable")]
    Unavailable,
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error(transparent)]
    Control(#[from] ControlError),
    #[error(transparent)]
    Host(#[from] HostError),
}

/// All desktop requests go through the owner. Stdout is reserved for JSON-RPC.
/// claim_dir is the runtime directory whose runtime.lock is claimed for the
/// duration of each desktop/overlay tool call (None disables per-call claiming,
/// e.g. in DryRun mode).
pub async fn serve_stdio(
    host: &LocalHost,
    claim_dir: Option<std::path::PathBuf>,
) -> Result<(), McpError> {
    serve_standalone(
        host,
        BufReader::new(io::stdin()),
        io::stdout(),
        claim_dir,
        false,
    )
    .await
}

pub async fn serve_stdio_with_hud_session(
    host: &LocalHost,
    claim_dir: Option<std::path::PathBuf>,
    use_hud_session: bool,
) -> Result<(), McpError> {
    serve_standalone(
        host,
        BufReader::new(io::stdin()),
        io::stdout(),
        claim_dir,
        use_hud_session,
    )
    .await
}

pub async fn serve_stdio_over_ipc(host: &IpcHost) -> Result<(), McpError> {
    serve_loop(host, BufReader::new(io::stdin()), io::stdout(), None).await
}

enum Packet {
    Request(Value),
    Response(Value),
}

impl Packet {
    fn hold(&self) -> bool {
        self.calls("desktop_act")
            && matches!(self, Self::Request(r) if r["params"]["arguments"]["action"].get("hold").is_some())
    }

    fn priority(&self) -> bool {
        let Self::Request(r) = self else { return false };
        let args = &r["params"]["arguments"];
        self.calls("session_status") && args.get("get_result").is_some()
            || self.calls("desktop_act")
                && (args["action"].get("release").is_some()
                    || args["action"].get("release_all").is_some())
    }

    fn calls(&self, tool: &str) -> bool {
        matches!(self, Packet::Request(value)
            if value["method"] == "tools/call" && value["params"]["name"] == tool)
    }
}

/// Run the stdio protocol on any pair of asynchronous streams.
pub async fn serve_rw(
    control: ControlHandle,
    reader: impl AsyncBufRead + Unpin,
    writer: impl AsyncWrite + Unpin,
) -> Result<(), McpError> {
    serve_loop(&LocalHost::new(control), reader, writer, None).await
}

/// Run the standalone stdio protocol on any pair of asynchronous streams,
/// flushing pending replies and exiting once the session terminates.
pub async fn serve_rw_standalone(
    control: ControlHandle,
    reader: impl AsyncBufRead + Unpin,
    writer: impl AsyncWrite + Unpin,
) -> Result<(), McpError> {
    serve_standalone(&LocalHost::new(control), reader, writer, None, false).await
}

pub use serve_rw as serve_rw_attached;

pub async fn serve_rw_over_ipc(
    ipc: Arc<dyn DaemonIpc>,
    reader: impl AsyncBufRead + Unpin,
    writer: impl AsyncWrite + Unpin,
) -> Result<(), McpError> {
    serve_loop(&IpcHost::new(ipc), reader, writer, None).await
}

struct StopWatcher<'a> {
    control: &'a ControlHandle,
    events: broadcast::Receiver<SessionEvent>,
    terminated: bool,
    check_status: bool,
}

impl<'a> StopWatcher<'a> {
    async fn new(control: &'a ControlHandle) -> Result<Self, McpError> {
        let events = control.events().await?;
        let terminated = control.status().await?.state == SessionState::Terminated;
        Ok(Self {
            control,
            events,
            terminated,
            check_status: false,
        })
    }

    async fn wait(&mut self) {
        if self.terminated {
            return;
        }
        loop {
            if self.check_status {
                match self.control.status().await {
                    Ok(status) if status.state != SessionState::Terminated => {
                        self.check_status = false;
                    }
                    Ok(_) | Err(_) => {
                        self.terminated = true;
                        return;
                    }
                }
            }
            match self.events.recv().await {
                Ok(SessionEvent::State(SessionState::Terminated))
                | Err(broadcast::error::RecvError::Closed) => {
                    self.terminated = true;
                    return;
                }
                Ok(_) => {}
                Err(broadcast::error::RecvError::Lagged(_)) => {
                    self.check_status = true;
                }
            }
        }
    }
}

async fn serve_standalone(
    host: &LocalHost,
    reader: impl AsyncBufRead + Unpin,
    writer: impl AsyncWrite + Unpin,
    claim_dir: Option<std::path::PathBuf>,
    use_hud_session: bool,
) -> Result<(), McpError> {
    let stop = StopWatcher::new(host.control()).await?;
    let dispatcher = Dispatcher::new(host)
        .with_call_claim(claim_dir)
        .with_hud_session(use_hud_session);
    let result = serve_client(&dispatcher, reader, writer, Some(stop)).await;
    dispatcher.retire().await;
    result
}

/// Total time a desktop/overlay tool call waits for another process to release runtime.lock.
const CALL_CLAIM_WAIT: std::time::Duration = std::time::Duration::from_millis(3000);
/// Delay between runtime.lock attempts while waiting.
const CALL_CLAIM_RETRY: std::time::Duration = std::time::Duration::from_millis(75);

/// Tools that observe, act on, or draw over the desktop and therefore need the
/// process-level desktop claim while they run.
fn tool_needs_desktop_claim(name: &str) -> bool {
    matches!(
        name,
        "desktop_observe"
            | "desktop_act"
            | "overlay_annotate"
            | "overlay_agent_note"
            | "overlay_teleprompter"
    )
}

type SharedCallClaim = Arc<std::sync::Mutex<Option<control::DesktopClaim>>>;

/// RAII guard for one tool call's share of the process desktop claim. The OS
/// lock is released when the last overlapping call in this process finishes.
struct CallClaim {
    shared: SharedCallClaim,
    refs: Arc<()>,
    _guard: Arc<()>,
}

impl CallClaim {
    async fn acquire(
        shared: SharedCallClaim,
        refs: Arc<()>,
        serial: Arc<tokio::sync::Mutex<()>>,
        dir: &std::path::Path,
        wait: std::time::Duration,
        retry: std::time::Duration,
    ) -> Result<Self, control::ClaimError> {
        let _serial = serial.lock().await;
        {
            let held = shared.lock().unwrap();
            if held.is_some() {
                // An overlapping call in this process already holds the OS lock.
                let guard = refs.clone();
                drop(held);
                return Ok(Self {
                    shared,
                    refs,
                    _guard: guard,
                });
            }
        }
        let claim = acquire_call_claim(dir, wait, retry).await?;
        let mut held = shared.lock().unwrap();
        *held = Some(claim);
        let guard = refs.clone();
        drop(held);
        Ok(Self {
            shared,
            refs,
            _guard: guard,
        })
    }
}

impl Drop for CallClaim {
    fn drop(&mut self) {
        let mut held = self.shared.lock().unwrap();
        // refs is held by the Dispatcher plus two clones (refs, _guard) per live guard.
        if Arc::strong_count(&self.refs) <= 3 {
            *held = None;
        }
    }
}

/// Acquire runtime.lock, retrying briefly while another process holds it.
async fn acquire_call_claim(
    dir: &std::path::Path,
    wait: std::time::Duration,
    retry: std::time::Duration,
) -> Result<control::DesktopClaim, control::ClaimError> {
    let deadline = std::time::Instant::now() + wait;
    loop {
        match control::DesktopClaim::try_acquire(dir) {
            Err(control::ClaimError::Busy(_)) if std::time::Instant::now() < deadline => {
                tokio::time::sleep(retry).await;
            }
            other => return other,
        }
    }
}

async fn serve_loop(
    host: &dyn Host,
    reader: impl AsyncBufRead + Unpin,
    writer: impl AsyncWrite + Unpin,
    stop: Option<StopWatcher<'_>>,
) -> Result<(), McpError> {
    let dispatcher = Dispatcher::new(host);
    let result = serve_client(&dispatcher, reader, writer, stop).await;
    dispatcher.retire().await;
    result
}

async fn serve_client(
    dispatcher: &Dispatcher<'_>,
    mut reader: impl AsyncBufRead + Unpin,
    mut writer: impl AsyncWrite + Unpin,
    mut stop: Option<StopWatcher<'_>>,
) -> Result<(), McpError> {
    let mut line = Vec::new();
    let mut queued = VecDeque::<Packet>::new();
    let mut eof = false;
    loop {
        let terminated = stop.as_ref().is_some_and(|watch| watch.terminated);
        let packet = match queued.pop_front() {
            Some(packet) => packet,
            None if eof || terminated => break,
            None => {
                tokio::select! {
                    biased;
                    _ = async { stop.as_mut().unwrap().wait().await }, if stop.is_some() => break,
                    read = reader.read_until(b'\n', &mut line) => {
                        if read? == 0 {
                            break;
                        }
                        decode(&mut line)
                    }
                }
            }
        };
        // Keep ordinary requests and responses ordered. A stop must still reach
        // the owner while a slow action or capture is waiting on the same pipe.
        let hold = packet.hold();
        let active = dispatcher.packet(packet);
        tokio::pin!(active);
        let response = loop {
            let watching = stop.as_ref().is_some_and(|watch| !watch.terminated);
            let stopped = stop.as_ref().is_some_and(|watch| watch.terminated);
            tokio::select! {
                biased;
                response = &mut active => break response,
                // A pipelined lookup may already be buffered behind the Hold.
                _ = std::future::ready(()), if hold && queued.iter().any(Packet::priority) => {
                    let index = queued.iter().position(Packet::priority).unwrap();
                    if let Some(reply) = dispatcher.packet(queued.remove(index).unwrap()).await {
                        write_response(&mut writer, reply).await?;
                    }
                }
                _ = async { stop.as_mut().unwrap().wait().await }, if watching => {}
                read = reader.read_until(b'\n', &mut line), if !eof && !stopped && queued.len() < 32 => {
                    if read? == 0 { eof = true; continue; }
                    let mut next = decode(&mut line);
                    if next.calls("session_stop") {
                        let status = dispatcher.host.status().await?;
                        if !matches!(status.state, SessionState::Paused | SessionState::Terminated | SessionState::Editing) {
                            let Some(reply) = dispatcher.packet(next).await else { continue; };
                            next = Packet::Response(reply);
                        }
                    }
                    queued.push_back(next);
                }
            }
        };
        if let Some(response) = response {
            write_response(&mut writer, response).await?;
        }
    }
    Ok(())
}

async fn write_response(
    writer: &mut (impl AsyncWrite + Unpin),
    response: Value,
) -> Result<(), McpError> {
    let mut encoded = serde_json::to_vec(&response)?;
    encoded.push(b'\n');
    writer.write_all(&encoded).await?;
    writer.flush().await?;
    Ok(())
}

fn decode(line: &mut Vec<u8>) -> Packet {
    let request = match serde_json::from_slice(line) {
        Ok(value) => Packet::Request(value),
        Err(_) => {
            Packet::Response(json!({"jsonrpc":"2.0","id":null,"error":error(-32700,"Parse error")}))
        }
    };
    line.clear();
    request
}

fn error(code: i32, message: impl Into<String>) -> Value {
    json!({"code": code, "message": message.into()})
}

/// One client, independent of JSON-RPC framing. Only the Owner can issue its
/// registration. Priority calls never borrow a pending action's view state.
pub struct Dispatcher<'a> {
    host: &'a dyn Host,
    session: Mutex<Option<Arc<ClientSession<'a>>>>,
    /// Standalone MCP only: claim runtime.lock for each desktop/overlay tool call.
    call_claim_dir: Option<std::path::PathBuf>,
    /// Standalone non-headless MCP: hand HUD state to resident deskdive hud-session.
    use_hud_session: bool,
    /// Shared by this process's overlapping tool calls (e.g. a priority Release
    /// arriving during a Hold) so they never contend on their own lock fd.
    call_claim: Arc<std::sync::Mutex<Option<control::DesktopClaim>>>,
    call_claim_refs: Arc<()>,
    /// Serializes first-time OS lock acquisition between this process's calls.
    call_claim_serial: Arc<tokio::sync::Mutex<()>>,
    /// MCP client identity from `initialize.params.clientInfo` (e.g. "Antigravity", "Codex").
    client_name: Mutex<Option<String>>,
    /// Active LLM model name reported via `hud_progress(model=...)`, `clientInfo.model`, or `DESKDIVE_MODEL`.
    reported_model: Mutex<Option<String>>,
    /// Unique per-connection owner UUID for multi-agent bubble isolation & reply routing.
    owner_id: String,
    /// Owning macOS GUI app (pid, name) walked from parent PID for zero-config idle-bubble focus.
    parent_app: Option<(u32, String)>,
    /// Optional generic reply hook (`DESKDIVE_REPLY_HOOK`: HTTP(S) URL or shell command).
    reply_hook: Option<String>,
    /// Optional isolated hud-session Unix socket override (for parallel multi-client tests).
    hud_socket_override: Option<std::path::PathBuf>,
    /// Tracks whether this connection has pushed at least one bubble (avoids reply polling overhead otherwise).
    has_pushed_bubble: std::sync::atomic::AtomicBool,
}

// Keep in-flight replies attached to their original Session, even if another
// call observes a reset while an image is being encoded.
struct ClientSession<'a> {
    id: String,
    host: &'a dyn Host,
    registration: tokio::sync::OnceCell<Option<HostCapabilities>>,
    read_caps: Mutex<Option<(ClientId, HostOperations)>>,
    last_activity: Mutex<Instant>,
    views: Mutex<ClientViews>,
}

impl<'a> Dispatcher<'a> {
    pub fn new(host: &'a dyn Host) -> Self {
        let env_model = std::env::var("DESKDIVE_MODEL")
            .ok()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
        let reply_hook = std::env::var(crate::hud_session::REPLY_HOOK_ENV)
            .ok()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
        Self {
            host,
            session: Mutex::default(),
            call_claim_dir: None,
            use_hud_session: false,
            call_claim: Arc::default(),
            call_claim_refs: Arc::new(()),
            call_claim_serial: Arc::default(),
            client_name: Mutex::new(None),
            reported_model: Mutex::new(env_model),
            owner_id: uuid::Uuid::new_v4().to_string(),
            parent_app: crate::overlay::resolve_parent_gui_app(),
            reply_hook,
            hud_socket_override: None,
            has_pushed_bubble: std::sync::atomic::AtomicBool::new(false),
        }
    }

    /// Connect this dispatcher directly to a specific `hud-session` Unix socket
    /// (enables isolated multi-client integration tests without touching global env vars).
    pub fn with_hud_socket(mut self, path: std::path::PathBuf) -> Self {
        self.hud_socket_override = Some(path);
        self.use_hud_session = true;
        self
    }

    /// Unique per-connection owner ID assigned to this MCP client.
    pub fn owner_id(&self) -> &str {
        &self.owner_id
    }

    fn hud_socket_path(&self, ensure: bool) -> Option<std::path::PathBuf> {
        if let Some(ref custom) = self.hud_socket_override {
            return Some(custom.clone());
        }
        if !self.use_hud_session {
            return None;
        }
        if ensure {
            let _ = crate::hud_session::ensure_running();
        }
        if crate::hud_session::is_socket_available() {
            crate::hud_session::default_socket_path().ok()
        } else {
            None
        }
    }

    fn active_model_label(&self) -> Option<String> {
        let model = self.reported_model.lock().unwrap().clone();
        let client = self.client_name.lock().unwrap().clone();
        crate::hud_session::format_active_model(model.as_deref(), client.as_deref())
    }

    fn publish_active_model(&self, ensure_hud: bool) -> Option<String> {
        let label = self.active_model_label();
        if let Some(ref model_label) = label {
            let sent = if let Some(sock) = self.hud_socket_path(ensure_hud) {
                #[cfg(unix)]
                {
                    crate::hud_session::set_model_at(&sock, Some(model_label.clone())).is_ok()
                }
                #[cfg(not(unix))]
                {
                    let _ = sock;
                    false
                }
            } else {
                false
            };
            if !sent && ensure_hud {
                crate::overlay::set_live_hud_model(Some(model_label.clone()));
            }
        }
        label
    }

    fn take_pending_user_replies(
        &self,
        bubble_id: Option<String>,
    ) -> Vec<crate::overlay::bubbles::BubbleReply> {
        if let Some(sock) = self.hud_socket_path(false) {
            #[cfg(unix)]
            {
                return crate::hud_session::take_bubble_replies_at(
                    &sock,
                    self.owner_id.clone(),
                    bubble_id,
                )
                .unwrap_or_default();
            }
            #[cfg(not(unix))]
            {
                let _ = sock;
            }
        }
        MCP_BUBBLES
            .lock()
            .unwrap()
            .take_replies(&self.owner_id, bubble_id.as_deref())
    }

    fn mark_owner_idle(&self) {
        if !self
            .has_pushed_bubble
            .load(std::sync::atomic::Ordering::Relaxed)
        {
            return;
        }
        if let Some(sock) = self.hud_socket_path(false) {
            #[cfg(unix)]
            {
                let _ = crate::hud_session::set_owner_status_at(
                    &sock,
                    self.owner_id.clone(),
                    crate::overlay::bubbles::BubbleAgentStatus::Idle,
                );
                return;
            }
            #[cfg(not(unix))]
            {
                let _ = sock;
            }
        }
        MCP_BUBBLES.lock().unwrap().set_owner_status(
            &self.owner_id,
            crate::overlay::bubbles::BubbleAgentStatus::Idle,
        );
    }

    fn with_call_claim(mut self, dir: Option<std::path::PathBuf>) -> Self {
        self.call_claim_dir = dir;
        self
    }

    pub fn with_hud_session(mut self, enabled: bool) -> Self {
        self.use_hud_session = enabled;
        self
    }

    async fn read(
        &self,
        renew_idle: bool,
    ) -> Result<(ControlStatus, Arc<ClientSession<'a>>), Value> {
        let status = self.host.status().await.map_err(host_error)?;
        let mut session = self.session.lock().unwrap();
        // Only a fresh read may replace an idle registration and its views.
        // Mutations and result lookups stay attached to the original scope.
        if session.as_ref().is_none_or(|s| {
            s.id != status.session_id
                || (renew_idle
                    && matches!(s.registration.get(), Some(Some(_)))
                    && s.last_activity.lock().unwrap().elapsed() >= control::REGISTRATION_TIMEOUT)
        }) {
            *session = Some(Arc::new(ClientSession {
                id: status.session_id.clone(),
                host: self.host,
                registration: Default::default(),
                read_caps: Default::default(),
                last_activity: Mutex::new(Instant::now()),
                views: Default::default(),
            }));
        }
        Ok((status, session.as_ref().unwrap().clone()))
    }

    // A priority Release must not wait on another status round trip. Never
    // re-register and retry a mutation when its original client has expired.
    async fn current(&self) -> Result<Arc<ClientSession<'a>>, Value> {
        let client = self.session.lock().unwrap().clone();
        match client {
            Some(client) => Ok(client),
            None => Ok(self.read(false).await?.1),
        }
    }
}

impl ClientSession<'_> {
    async fn capabilities(&self) -> Result<Option<&HostCapabilities>, HostError> {
        let caps = self
            .registration
            .get_or_try_init(|| async {
                let Some(host) = self.host.external() else {
                    return Ok(None);
                };
                let sent = Instant::now();
                match host.request(ExternalRequest::RegisterClient).await {
                    Ok(ExternalReply::Registered(caps)) => {
                        *self.last_activity.lock().unwrap() = sent;
                        Ok(Some(caps))
                    }
                    Err(HostError::ProtocolMismatch(reason))
                        if reason == crate::host::ipc::EXTERNAL_UNSUPPORTED =>
                    {
                        Ok(None)
                    }
                    Err(err) => Err(err),
                    _ => Err(HostError::ProtocolMismatch("Expected registration".into())),
                }
            })
            .await?;
        Ok(caps.as_ref())
    }

    async fn read_capabilities(&self) -> Result<Option<(ClientId, HostOperations)>, HostError> {
        if let Some(caps) = *self.read_caps.lock().unwrap() {
            return Ok(Some(caps));
        }
        let caps = self
            .status_capabilities()
            .await?
            .map(|c| (c.client_scope, c.operations));
        *self.read_caps.lock().unwrap() = caps;
        Ok(caps)
    }

    async fn status_capabilities(&self) -> Result<Option<HostCapabilities>, HostError> {
        let Some(Some(original)) = self.registration.get() else {
            return Ok(self.capabilities().await?.cloned());
        };
        // IPC v2 negotiates capabilities on registration only. Probe current
        // policy without retiring the client that owns the Turn and results.
        let host = self.host.external().unwrap();
        let ExternalReply::Registered(mut current) =
            host.request(ExternalRequest::RegisterClient).await?
        else {
            return Err(HostError::ProtocolMismatch("Expected registration".into()));
        };
        if current.client_scope != original.client_scope {
            host.request(ExternalRequest::RetireClient {
                client: current.client_scope,
            })
            .await?;
            current.client_scope = original.client_scope;
        }
        Ok(Some(current))
    }
}

impl Drop for Dispatcher<'_> {
    fn drop(&mut self) {
        self.mark_owner_idle();
    }
}

impl Dispatcher<'_> {
    pub async fn retire(self) {
        self.mark_owner_idle();
        let session = self.session.lock().unwrap().take();
        if let Some(session) = session
            && let Some(Some(caps)) = session.registration.get()
            && let Some(host) = self.host.external()
        {
            let _ = host
                .request(ExternalRequest::RetireClient {
                    client: caps.client_scope,
                })
                .await;
        }
    }

    async fn packet(&self, packet: Packet) -> Option<Value> {
        match packet {
            Packet::Request(request) => self.dispatch(request).await,
            Packet::Response(response) => Some(response),
        }
    }

    pub async fn dispatch(&self, request: Value) -> Option<Value> {
        let _req = crate::logging::next_req();
        let id = request.get("id");
        let method = request.get("method").and_then(Value::as_str);
        if request["jsonrpc"] != "2.0"
            || method.is_none()
            || id.is_some_and(|id| !id.is_string() && !id.is_i64() && !id.is_u64())
        {
            return Some(
                json!({"jsonrpc":"2.0","id":null,"error":error(-32600,"Invalid Request")}),
            );
        }
        // Notifications carry no id. In particular, never run a fire-and-forget mutation.
        let id = id?;
        let params = request.get("params").cloned().unwrap_or_else(|| json!({}));
        let response = match self.method(method?, params).await {
            Ok(result) => json!({"jsonrpc":"2.0", "id":id, "result":result}),
            Err(error) => json!({"jsonrpc":"2.0", "id":id, "error":error}),
        };
        Some(response)
    }

    async fn method(&self, method: &str, params: Value) -> Result<Value, Value> {
        if !params.is_object() {
            return Err(error(-32602, "Invalid params"));
        }
        match method {
            "initialize" => {
                if let Some(info) = params.get("clientInfo").and_then(Value::as_object) {
                    let client = info
                        .get("title")
                        .and_then(Value::as_str)
                        .or_else(|| info.get("name").and_then(Value::as_str))
                        .map(|s| s.trim().to_owned())
                        .filter(|s| !s.is_empty());
                    if let Some(client) = client {
                        *self.client_name.lock().unwrap() = Some(client);
                    }
                    if let Some(model) = info
                        .get("model")
                        .and_then(Value::as_str)
                        .map(|s| s.trim().to_owned())
                        .filter(|s| !s.is_empty())
                    {
                        *self.reported_model.lock().unwrap() = Some(model);
                    }
                    if self.use_hud_session {
                        // Update an already-running hud-session without spawning a new one
                        // on passive MCP initialize handshakes (prevents ghost auto-restarts after Quit).
                        let _ = self.publish_active_model(false);
                    }
                }
                let version = params["protocolVersion"]
                    .as_str()
                    .filter(|v| matches!(*v, "2024-11-05" | "2025-03-26" | "2025-06-18"))
                    .unwrap_or("2025-11-25");
                Ok(json!({
                    "protocolVersion":version,
                    "capabilities":{"tools":{"listChanged":false}},
                    "serverInfo":{"name":"deskdive","version":env!("CARGO_PKG_VERSION")}
                }))
            }
            "ping" => Ok(json!({})),
            "tools/call" => self.call(params).await,
            "tools/list" => Ok(json!({"tools":tools()})),
            _ => Err(error(-32601, "Method not found")),
        }
    }
}

fn tools() -> Value {
    let number = json!({"type":"integer","minimum":0});
    let text = json!({"type":"string"});
    let id = json!({"type":"string","pattern":"^[0-9]+$"});
    let source = json!({"type":"object","required":["surface_id","observation_id"],
        "properties":{"surface_id":id,"observation_id":id}});
    let coordinates = json!({"type":["string","object"],"properties":{"view_normalized":id},
        "description":"source_normalized or {view_normalized: view_id}."});
    let step = json!({"type":"object","required":["step"],"properties":{"step":{"type":"object",
        "description":"Step from session_status get_result."}}});
    let empty = json!({"type":"object","properties":{},"additionalProperties":false});
    let point = json!({
        "type":"object","required":["x","y"],
        "properties":{"x":{"type":"number","minimum":0,"maximum":1},"y":{"type":"number","minimum":0,"maximum":1}}
    });
    let target = json!({"type":"object","minProperties":1,"maxProperties":1,"additionalProperties":false,
        "properties":{"point":point,"query":text,"node":{"type":"integer","minimum":0}}});
    let positive = json!({"type":"integer","minimum":1});
    let rect = json!({"type":"object","required":["x","y","width","height"],
        "properties":{"x":{"type":"integer"},"y":{"type":"integer"},"width":positive,"height":positive}});
    let envelope = json!({
        "type":"object","required":["session_id","generation_id","seq","command_id","scene_revision"],
        "properties":{"session_id":text,"generation_id":number,"seq":number,"command_id":text,
            "observation_id":{"type":["integer","null"]},"scene_revision":number}
    });
    let circle = json!({"type":"object","required":["center","radius_px"],"properties":{"center":point,"radius_px":{"type":"number","exclusiveMinimum":0}}});
    let box_shape = json!({"type":"object","required":["bounds"],"properties":{"bounds":rect}});
    let arrow =
        json!({"type":"object","required":["from","to"],"properties":{"from":point,"to":point}});
    let label =
        json!({"type":"object","required":["at","text"],"properties":{"at":point,"text":text}});
    let shape = json!({"type":"object","minProperties":1,"maxProperties":1,"additionalProperties":false,"properties":{
        "circle":circle,
        "box":box_shape,
        "normalized_rect":{"type":"object","required":["top_left","bottom_right"],"properties":{"top_left":point,"bottom_right":point},"additionalProperties":false},
        "arrow":arrow,
        "label":label
    }});
    // Hosts mix the `action` vocabulary (`key`, `text`, hold's `duration_ms`) with
    // `update.block` (`press_key`, `type_text`, `ms`). Advertise both spellings.
    let chord = json!({
        "type":["array","string"],
        "items":text,
        "minItems":1,
        "description":"Key names as a sequence such as [\"Command\",\"Space\"], or a '+' chord string such as cmd+space."
    });
    let press_key = json!({
        "type":"object",
        "required":["chord"],
        "properties":{"chord":chord},
        "description":"Physical key chord. `key` and `press_key` are the same action."
    });
    let type_text = json!({
        "type":"object",
        "required":["text"],
        "properties":{"text":text},
        "description":"Type literal text. `text` (string or {text}) is accepted as an alias of `type_text` in blocks."
    });
    let wait_ms = json!({
        "type":"object",
        "properties":{"ms":number,"duration_ms":number,"secs":number,"nanos":number},
        "description":"Pause. `ms` is canonical for blocks; `duration_ms` is the same millisecond field (also used by hold). Action-form {secs,nanos} is accepted."
    });
    let action = json!({
        "type":"object",
        "description":"Exactly one action key (for stopping or clearing overlays, use session_stop or overlay_annotate with shapes: []).",
        "minProperties":1,
        "maxProperties":1,
        "additionalProperties":false,
        "properties":{
            "text":{"type":"string","description":"Type literal text via Unicode injection; this is not a physical key press, so pages may see an empty KeyboardEvent.code. For a real key press (games, shortcut handlers), use key with a single-character chord instead. `type_text` is accepted as an alias."},
            "type_text":type_text,
            "key":press_key,
            "press_key":press_key,
            "click":{"type":"object","required":["target","button","count"],"properties":{"target":target,"button":{"type":"string","enum":["left","right","middle"]},"count":{"type":"integer","minimum":1,"maximum":255}}},
            "move":{"type":"object","required":["target"],"properties":{"target":target}},
            "drag":{"type":"object","required":["from","to"],"properties":{"from":target,"to":target}},
            "scroll":{"type":"object","required":["target","delta"],"properties":{"target":target,"delta":{"type":"integer"}}},
            "inspect":{"type":"object","properties":{"target":target}},
            "wait":{"type":"object","properties":{"secs":number,"nanos":number,"ms":number,"duration_ms":number},"description":"Pause. Canonical action form is {secs,nanos}; `ms` and `duration_ms` are millisecond aliases."},
            "begin_turn":empty,
            "finish":{"type":"object","required":["turn_id"],"properties":{"turn_id":id}},
            "hold":{"type":"object","required":["inputs","duration_ms"],"properties":{
                "duration_ms":positive,"inputs":{"type":"object","properties":{
                    "keys":{"type":"object","required":["keys"],"properties":{"keys":{"type":"array","items":text,"minItems":1,"maxItems":2},"modifier":text}},
                    "button":{"type":"object","required":["button","anchor"],"properties":{"button":text,"anchor":point}}
                }}}},
            "release":step,
            "release_all":step,
            "circle":circle,
            "box":box_shape,
            "arrow":arrow,
            "label":label
        }
    });
    let wait_until = json!({
        "oneOf": [
            {"type":"string","enum":["focus_changed","editable"]},
            {"type":"object","required":["app"],"properties":{"app":text},"additionalProperties":false}
        ]
    });
    let block_step = json!({
        "type":"object",
        "minProperties":1,
        "maxProperties":1,
        "additionalProperties":false,
        "properties":{
            "move":{"type":"object","required":["target"],"properties":{"target":target}},
            "click":{"type":"object","required":["target"],"properties":{"target":target,"button":{"type":"string","enum":["left","right","middle"],"default":"left"},"count":{"type":"integer","minimum":1,"maximum":255,"default":1}}},
            "type_text":type_text,
            "text":{"description":"Alias of type_text; a string is wrapped as {text}."},
            "press_key":press_key,
            "key":press_key,
            "scroll":{"type":"object","required":["target","delta"],"properties":{"target":target,"delta":{"type":"integer"}}},
            "wait":wait_ms,
            "wait_until":{"type":"object","required":["until"],"properties":{"ms":number,"duration_ms":number,"secs":number,"nanos":number,"until":wait_until},"additionalProperties":false,"description":"Poll every 25ms up to ms ceiling and exit the instant until ('focus_changed', 'editable', or {app: 'Name'}) is satisfied. `duration_ms` is an alias of `ms`."}
        }
    });
    let update = json!({"type":"object","minProperties":1,"maxProperties":1,"additionalProperties":false,
    "properties":{
        "ready":action,
        "block":{"type":"array","items":block_step,"minItems":1,"maxItems":crate::control::ActionBlock::MAX_STEPS,"description":"Front-load up to 16 optimistic steps in one call with wait_until checkpoints (e.g. Spotlight -> wait_until(app) -> Cmd+T -> wait_until(editable) -> type_text URL -> Return). Pair with post_action='client_managed' and return_observation=false when following up with desktop_read_page, or return_observation=true for a settled post-block frame."},
        "semantic_action":{"type":"object","required":["intent","target","expected_effect"],
            "properties":{"intent":{"type":"string","description":"Use open_url, launch_app, focus_window or clipboard_paste for native operations."},"target":text,"expected_effect":text}}
    }});
    json!([
        {"name":"desktop_observe","description":"Capture a HUD-free JPEG or compact accessibility (AX) tree. For reading web pages, docs, or Electron views in Safari/Chrome/Tuile without scrolling, prefer desktop_read_page (~50-200ms). For ~80ms control lookups without images, pass include_image=false. Optional roi crops virtual desktop pixels before max_size scaling. Keep using full source bounds for normalized desktop_act points.","inputSchema":{
            "type":"object","additionalProperties":false,"properties":{
                "monitor_id":{"type":"string","minLength":1},
                "include_image":{"type":"boolean","default":true},
                "source":source,
                "max_size":{"type":"array","items":positive,"minItems":2,"maxItems":2},
                "roi":rect,
                "since_observation_id":{"type":"integer","minimum":0,"description":"Pass the latest observation ID from this connection to omit unchanged images."}
            }}},
        {"name":"desktop_read_page","description":"Fast structured/DOM page reader (~50-200ms) for Safari, Google Chrome, and Electron/native windows. Extracts live URL, title, headings, full document text (including below the fold without scrolling), clickable links (with URLs & pixel bounds), and interactive controls in one call. Never reads editable or secure password field values. Always prefer this over vision-scrolling when reading web pages or docs.","inputSchema":{
            "type":"object","additionalProperties":false,"properties":{
                "max_chars":{"type":"integer","minimum":200,"maximum":40000,"default":12000,"description":"Maximum characters of readable document text to return."},
                "include_bounds":{"type":"boolean","default":true,"description":"Include screen pixel bounds on extracted links and interactive controls."}
            }}},
        {"name":"desktop_act","description":"Submit one action or front-loaded update.block (up to 16 steps). Non-spatial keyboard/Spotlight/wait_until blocks can run directly on Turn 1 without a prior desktop_observe or envelope. Prefer front-loading Spotlight (Cmd+Space) + wait_until checkpoints + standard macOS shortcuts (Cmd+T, Cmd+N, Cmd+L, Cmd+W, Cmd+A, Tab, Return) in one update.block with post_action='client_managed' and following web/doc navigation with desktop_read_page instead of vision-scrolling. Guide blocks desktop input. DryRun returns a plan. StepConfirm and destructive actions require local confirmation.","inputSchema":{
            "type":"object","properties":{
                "envelope":envelope,"action":action,"update":update,"coordinates":coordinates,
                "request_id":{"type":"string","pattern":"^[0-9]+$","description":"Increasing ID for correlated actions, required for turn and hold controls."},
                "post_action":{"type":"string","enum":["automatic","client_managed"],"default":"automatic","description":"For point moves, clicks, scrolls, keys, text, waits and blocks, client_managed skips optional verification. Local review and progress checks still apply."},
                "return_observation":{"type":"boolean","default":false,"description":"Return a compact settled JPEG after applying a point move, click, scroll, key, text, wait or block. A missing image does not undo the action."}
            },"additionalProperties":false}},
        {"name":"overlay_annotate","description":"Append shapes on the captured desktop, including in Guide. An empty list clears the canvas. Unavailable during review.","inputSchema":{
            "type":"object","properties":{"envelope":envelope,"base_revision":number,"request_id":id,"shapes":{"type":"array","items":shape}},"required":["shapes"],"additionalProperties":false}},
        {"name":"overlay_agent_note","description":"Post, update, or dismiss a synchronized agent on-screen note (excluded from screenshots).","inputSchema":{
            "type":"object","properties":{
                "action":{"type":"string","enum":["post","update","dismiss"]},
                "step_label":{"type":"string"},
                "body":{"type":"string"},
                "anchor":{"type":"object","properties":{"x":{"type":"integer"},"y":{"type":"integer"},"width":{"type":"integer","minimum":1},"height":{"type":"integer","minimum":1}},"required":["x","y","width","height"],"additionalProperties":false}
            },"required":["action"],"additionalProperties":false}},
        {"name":"overlay_teleprompter","description":"Control the floating capture-excluded macOS Teleprompter panel (load text/file, play/pause, speed, font size, hide/show).","inputSchema":{
            "type":"object","properties":{
                "action":{"type":"string","enum":["load_text","load_file","play","pause","toggle_play","set_speed","set_font_size","show","hide"]},
                "title":{"type":"string"},
                "content":{"type":"string"},
                "path":{"type":"string"},
                "speed":{"type":"number","minimum":0.5,"maximum":2.5},
                "font_size_pt":{"type":"number","minimum":12.0,"maximum":28.0}
            },"required":["action"],"additionalProperties":false}},
        {"name":"overlay_window_attention","description":"Highlight a specific app window with an amber 'Needs you in this app' outline and badge (click-through and capture-excluded). Supply app name (auto-resolves live window bounds on macOS) and/or explicit bounds, or action='clear' to remove it.","inputSchema":{
            "type":"object","properties":{
                "action":{"type":"string","enum":["show","clear"],"default":"show"},
                "app":{"type":"string","description":"Application name whose frontmost window should be outlined (e.g. 'Mail', 'Safari', 'Tuile')."},
                "label":{"type":"string","description":"Short badge label perched on the top edge (defaults to 'Needs you in <app>')."},
                "bounds":{"type":"object","properties":{"x":{"type":"integer"},"y":{"type":"integer"},"width":{"type":"integer","minimum":1},"height":{"type":"integer","minimum":1}},"required":["x","y","width","height"],"additionalProperties":false}
            },"additionalProperties":false}},
        {"name":"overlay_bubble","description":"Pop up one or more dismissible, replyable on-screen message bubbles front-and-center (capture-excluded, non-activating until the user clicks Reply, screenshotable). Every bubble is replyable and tagged with this agent's model/client badge and isolated owner_id so concurrent agents never clobber or read each other's replies. Pass wait_reply=true on push (or action='wait_reply') to block until the user submits a reply, or call action='take_replies' / rely on automatic user_replies attached to your next DeskDive tool response.","inputSchema":{
            "type":"object","properties":{
                "action":{"type":"string","enum":["push","wait_reply","take_replies","dismiss","clear","list"],"default":"push"},
                "id":{"type":"string","description":"Optional bubble ID (updates your own bubble on push, auto-disambiguates if owned by another agent, or targets one bubble on wait_reply/take_replies/dismiss)."},
                "title":{"type":"string","description":"Optional short header (e.g. 'Mail' or 'Tuile')."},
                "body":{"type":"string","description":"Message text to display in the bubble (required for action='push')."},
                "tone":{"type":"string","enum":["info","attention","urgent"],"default":"info"},
                "wait_reply":{"type":"boolean","default":false,"description":"When true on action='push', keep this tool call open until the user submits a reply to the bubble or timeout_secs expires."},
                "timeout_secs":{"type":"integer","minimum":1,"maximum":600,"default":120,"description":"Maximum seconds to wait for a user reply when wait_reply=true or action='wait_reply'."}
            },"additionalProperties":false}},
        {"name":"hud_progress","description":"Update the Control HUD pill with a live step description and optional n/x progress ring (e.g. before thinking, reading screenshots, or starting the next step). Pass your LLM model name in `model` on the first call of a task so the Quick Panel displays the active model. Pass done=true to clear progress and return the pill to Ready.","inputSchema":{
            "type":"object","properties":{
                "step":{"type":"string","description":"Short plain-English description of what you are doing right now (e.g. 'Opening Tuile in Spotlight')."},
                "current":{"type":"integer","minimum":0,"maximum":999,"description":"Current step number n in an n/x task sequence."},
                "total":{"type":"integer","minimum":1,"maximum":999,"description":"Total steps x in an n/x task sequence."},
                "model":{"type":"string","description":"Active LLM model name driving DeskDive (e.g. 'Gemini Neon High', 'Claude Opus 4.6', 'GPT-5.4'). Displayed in the DeskDive Quick Panel."},
                "done":{"type":"boolean","default":false,"description":"Clear the active step and progress ring and return the pill to Ready."}
            },"additionalProperties":false}},
        {"name":"session_status","description":"Read session state, look up a result, or take a HUD command addressed to this client.","inputSchema":{
            "type":"object","properties":{
                "get_result":id,
                "take_command":{"type":"boolean","const":true,"description":"Consume one command. Supply request_id and omit get_result."},
                "request_id":{"type":"string","pattern":"^[0-9]+$","description":"Increasing request ID for take_command, shared with correlated actions."}
            },"additionalProperties":false}},
        {"name":"session_resume","description":"Check whether local control has resumed. This read-only check cannot clear a pause, stop, edit or pending review.","inputSchema":empty},
        {"name":"session_stop","description":"Stop automation, release held input and flush audio.","inputSchema":empty}
    ])
}

static MCP_AGENT_NOTES: std::sync::LazyLock<Mutex<crate::overlay::surfaces::AgentNoteStore>> =
    std::sync::LazyLock::new(|| Mutex::new(crate::overlay::surfaces::AgentNoteStore::new()));
static MCP_TELEPROMPTER: std::sync::LazyLock<Mutex<crate::overlay::surfaces::TeleprompterState>> =
    std::sync::LazyLock::new(|| Mutex::new(crate::overlay::surfaces::TeleprompterState::new()));
static MCP_BUBBLES: std::sync::LazyLock<Mutex<crate::overlay::bubbles::MessageBubbleStore>> =
    std::sync::LazyLock::new(|| Mutex::new(crate::overlay::bubbles::MessageBubbleStore::new()));

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct McpReadPageArgs {
    max_chars: Option<usize>,
    include_bounds: Option<bool>,
}

async fn handle_mcp_read_page(args: Value) -> Result<Value, Value> {
    let req: McpReadPageArgs = params(args)?;
    let defaults = crate::desktop::semantic::page::PageReadOptions::default();
    let opts = crate::desktop::semantic::page::PageReadOptions {
        max_chars: req.max_chars.unwrap_or(defaults.max_chars),
        include_bounds: req.include_bounds.unwrap_or(defaults.include_bounds),
        timeout_ms: defaults.timeout_ms,
    };
    let page = crate::desktop::semantic::page::read_active_page(opts)
        .await
        .map_err(|err| error(-32000, err.to_string()))?;
    Ok(tool_result(json!(page), false))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct McpHudProgressArgs {
    step: Option<String>,
    current: Option<u16>,
    total: Option<u16>,
    model: Option<String>,
    #[serde(default)]
    done: bool,
}

fn handle_mcp_hud_progress(dispatcher: &Dispatcher<'_>, args: Value) -> Result<Value, Value> {
    let req: McpHudProgressArgs = params(args)?;
    let progress = match (req.current, req.total) {
        (Some(current), Some(total)) if total > 0 => Some(crate::hud_session::TaskProgress {
            current: current.min(total),
            total,
        }),
        (None, None) => None,
        _ => {
            return Err(error(
                -32602,
                "Pass both current and total (with total >= 1), or omit both",
            ));
        }
    };
    if let Some(model) = req
        .model
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
    {
        *dispatcher.reported_model.lock().unwrap() = Some(model);
    }
    let active_model = dispatcher.publish_active_model(!req.done);
    let step = req
        .step
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    let updated_resident = if let Some(sock) = dispatcher.hud_socket_path(!req.done) {
        #[cfg(unix)]
        {
            crate::hud_session::set_progress_at(&sock, step.clone(), progress, req.done).is_ok()
        }
        #[cfg(not(unix))]
        {
            let _ = sock;
            false
        }
    } else {
        false
    };
    if !updated_resident {
        if req.done {
            crate::overlay::set_live_hud_activity(false, Some("Ready".into()), None);
        } else {
            let text = match (progress, step.as_deref()) {
                (Some(p), Some(s)) => {
                    format!(
                        "{}/{} · {}…",
                        p.current,
                        p.total,
                        s.trim_end_matches(['…', '.'])
                    )
                }
                (Some(p), None) => format!("{}/{} · Working…", p.current, p.total),
                (None, Some(s)) => format!("{}…", s.trim_end_matches(['…', '.'])),
                (None, None) => "Working…".into(),
            };
            crate::overlay::set_live_hud_activity(
                true,
                Some(text),
                progress.map(crate::hud_session::TaskProgress::as_tuple),
            );
        }
    }
    Ok(tool_result(
        json!({
            "updated": true,
            "resident_hud": updated_resident,
            "step": step,
            "progress": progress,
            "active_model": active_model,
            "done": req.done,
        }),
        false,
    ))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct McpAgentNoteArgs {
    action: String,
    step_label: Option<String>,
    body: Option<String>,
    anchor: Option<Rect>,
}

fn handle_mcp_agent_note(args: Value) -> Result<Value, Value> {
    let req: McpAgentNoteArgs = params(args)?;
    let mut store = MCP_AGENT_NOTES.lock().unwrap();
    let note = match req.action.as_str() {
        "post" => store.post(req.step_label, req.body.unwrap_or_default(), req.anchor),
        "update" => store.update(req.step_label, req.body.unwrap_or_default(), req.anchor),
        "dismiss" => {
            store.dismiss();
            None
        }
        _ => return Err(error(-32602, "Invalid overlay_agent_note action")),
    };
    if !crate::hud_session::notify_agent_note_default(note.clone()) {
        crate::overlay::publish_live_agent_note(note.clone());
    }
    Ok(tool_result(json!({ "active_note": note }), false))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct McpTeleprompterArgs {
    action: String,
    title: Option<String>,
    content: Option<String>,
    path: Option<String>,
    speed: Option<f32>,
    font_size_pt: Option<f32>,
}

fn handle_mcp_teleprompter(args: Value) -> Result<Value, Value> {
    let req: McpTeleprompterArgs = params(args)?;
    let mut tp = MCP_TELEPROMPTER.lock().unwrap();
    match req.action.as_str() {
        "load_text" => {
            tp.load_text(
                req.title.unwrap_or_else(|| "notes.md".into()),
                req.content.as_deref().unwrap_or_default(),
            );
        }
        "load_file" => {
            let path = req
                .path
                .as_deref()
                .ok_or_else(|| error(-32602, "Missing path"))?;
            tp.load_file(std::path::Path::new(path))
                .map_err(|e| error(-32000, format!("Failed to load file: {e}")))?;
        }
        "play" => {
            tp.playing = !tp.lines.is_empty();
        }
        "pause" => {
            tp.playing = false;
        }
        "toggle_play" => {
            tp.toggle_play();
        }
        "set_speed" => {
            if let Some(s) = req.speed {
                tp.set_speed(s);
            }
        }
        "set_font_size" => {
            if let Some(pt) = req.font_size_pt {
                tp.set_font_size(pt);
            }
        }
        "show" => tp.show(),
        "hide" => tp.hide(),
        _ => return Err(error(-32602, "Invalid overlay_teleprompter action")),
    }
    crate::overlay::sync_teleprompter_panel(&tp);
    Ok(tool_result(json!({ "teleprompter": &*tp }), false))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct McpWindowAttentionArgs {
    #[serde(default = "default_show_action")]
    action: String,
    app: Option<String>,
    label: Option<String>,
    bounds: Option<Rect>,
}

fn default_show_action() -> String {
    "show".into()
}

fn handle_mcp_window_attention(args: Value, use_hud_session: bool) -> Result<Value, Value> {
    let req: McpWindowAttentionArgs = params(args)?;
    let attention = match req.action.as_str() {
        "clear" => None,
        "show" => {
            let (resolved_app, bounds) = match (req.bounds, req.app.as_deref()) {
                (Some(b), app) => (app.map(str::to_owned), b),
                (None, Some(app_query)) => {
                    #[cfg(target_os = "macos")]
                    {
                        crate::desktop::macos::find_window_bounds_by_app(app_query)
                            .map(|(app, b)| (Some(app), b))
                            .ok_or_else(|| {
                                error(
                                    -32000,
                                    format!("No visible window found for app '{app_query}'"),
                                )
                            })?
                    }
                    #[cfg(not(target_os = "macos"))]
                    {
                        let _ = app_query;
                        return Err(error(
                            -32602,
                            "Explicit bounds are required for overlay_window_attention on this OS",
                        ));
                    }
                }
                (None, None) => {
                    return Err(error(-32602, "Provide app or bounds when action is 'show'"));
                }
            };
            Some(crate::overlay::surfaces::WindowAttention {
                bounds,
                app: resolved_app,
                label: req.label,
            })
        }
        _ => return Err(error(-32602, "Invalid overlay_window_attention action")),
    };
    if use_hud_session {
        let _ = crate::hud_session::ensure_running();
    }
    let delivered = if use_hud_session {
        crate::hud_session::notify_window_attention_default(attention.clone())
    } else {
        false
    };
    if !delivered {
        crate::overlay::publish_live_window_attention(attention.clone());
    }
    Ok(tool_result(
        json!({
            "active_attention": attention,
            "hud_session": delivered,
        }),
        false,
    ))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct McpBubbleArgs {
    #[serde(default = "default_push_action")]
    action: String,
    id: Option<String>,
    title: Option<String>,
    body: Option<String>,
    #[serde(default)]
    tone: crate::overlay::bubbles::BubbleTone,
    #[serde(default)]
    wait_reply: bool,
    timeout_secs: Option<u64>,
}

fn default_push_action() -> String {
    "push".into()
}

async fn handle_mcp_bubble(dispatcher: &Dispatcher<'_>, args: Value) -> Result<Value, Value> {
    let req: McpBubbleArgs = params(args)?;
    let sock = dispatcher.hud_socket_path(true);
    let owner_id = dispatcher.owner_id.clone();
    let timeout = std::time::Duration::from_secs(req.timeout_secs.unwrap_or(120).clamp(1, 600));

    match req.action.as_str() {
        "push" => {
            let body = req.body.unwrap_or_default();
            if body.trim().is_empty() {
                return Err(error(-32602, "Missing body for overlay_bubble push"));
            }
            dispatcher
                .has_pushed_bubble
                .store(true, std::sync::atomic::Ordering::Relaxed);
            let spec = crate::overlay::bubbles::BubblePushSpec {
                id: req.id.clone(),
                title: req.title.clone(),
                body,
                tone: req.tone,
                owner_id: Some(owner_id.clone()),
                agent_label: dispatcher.active_model_label(),
                status: if req.wait_reply {
                    crate::overlay::bubbles::BubbleAgentStatus::Waiting
                } else {
                    crate::overlay::bubbles::BubbleAgentStatus::Active
                },
                parent_app_pid: dispatcher.parent_app.as_ref().map(|(pid, _)| *pid),
                parent_app_name: dispatcher.parent_app.as_ref().map(|(_, name)| name.clone()),
                reply_hook: dispatcher.reply_hook.clone(),
            };
            let (pushed_id, bubbles, hud_session) = if let Some(ref sock_path) = sock {
                #[cfg(unix)]
                {
                    match crate::hud_session::push_bubble_spec_at(sock_path, spec.clone()) {
                        Ok((pushed_id, list)) => (pushed_id, list, true),
                        Err(_) => {
                            let mut store = MCP_BUBBLES.lock().unwrap();
                            let pushed = store.push_owned(spec);
                            let list = store.list();
                            if dispatcher.use_hud_session {
                                crate::overlay::sync_live_bubbles(&list);
                            }
                            (pushed.map(|b| b.id), list, false)
                        }
                    }
                }
                #[cfg(not(unix))]
                {
                    let _ = sock_path;
                    let mut store = MCP_BUBBLES.lock().unwrap();
                    let pushed = store.push_owned(spec);
                    (pushed.map(|b| b.id), store.list(), false)
                }
            } else {
                let mut store = MCP_BUBBLES.lock().unwrap();
                let pushed = store.push_owned(spec);
                let list = store.list();
                if dispatcher.use_hud_session {
                    crate::overlay::sync_live_bubbles(&list);
                }
                (pushed.map(|b| b.id), list, false)
            };

            let mut payload = json!({
                "owner_id": owner_id,
                "bubble_id": pushed_id,
                "bubbles": bubbles,
                "count": bubbles.len(),
                "hud_session": hud_session,
            });

            if req.wait_reply
                && let Some(ref bid) = pushed_id
            {
                if hud_session && let Some(ref sock_path) = sock {
                    #[cfg(unix)]
                    {
                        match crate::hud_session::wait_bubble_reply_at(
                            sock_path,
                            owner_id.clone(),
                            bid.clone(),
                            timeout,
                        )
                        .await
                        {
                            Ok((reply, timed_out)) => {
                                payload["reply"] = json!(reply);
                                payload["timed_out"] = json!(timed_out);
                            }
                            Err(err) => {
                                return Err(error(-32000, err.to_string()));
                            }
                        }
                    }
                } else {
                    let reply = MCP_BUBBLES
                        .lock()
                        .unwrap()
                        .take_replies(&owner_id, Some(bid))
                        .into_iter()
                        .next();
                    payload["timed_out"] = json!(reply.is_none());
                    payload["reply"] = json!(reply);
                }
            }
            Ok(tool_result(payload, false))
        }
        "wait_reply" => {
            let bid = req
                .id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| error(-32602, "Missing id for overlay_bubble wait_reply"))?
                .to_owned();
            if let Some(ref sock_path) = sock {
                #[cfg(unix)]
                {
                    match crate::hud_session::wait_bubble_reply_at(
                        sock_path,
                        owner_id.clone(),
                        bid.clone(),
                        timeout,
                    )
                    .await
                    {
                        Ok((reply, timed_out)) => Ok(tool_result(
                            json!({
                                "owner_id": owner_id,
                                "bubble_id": bid,
                                "reply": reply,
                                "timed_out": timed_out,
                                "hud_session": true,
                            }),
                            false,
                        )),
                        Err(err) if err.kind() == std::io::ErrorKind::PermissionDenied => {
                            Err(error(-32602, err.to_string()))
                        }
                        Err(err) => Err(error(-32000, err.to_string())),
                    }
                }
                #[cfg(not(unix))]
                {
                    let _ = sock_path;
                    Err(error(-32000, "hud-session unavailable on this OS"))
                }
            } else {
                let mut store = MCP_BUBBLES.lock().unwrap();
                store
                    .verify_owner(&bid, &owner_id)
                    .map_err(|m| error(-32602, m))?;
                let reply = store.take_replies(&owner_id, Some(&bid)).into_iter().next();
                Ok(tool_result(
                    json!({
                        "owner_id": owner_id,
                        "bubble_id": bid,
                        "timed_out": reply.is_none(),
                        "reply": reply,
                        "hud_session": false,
                    }),
                    false,
                ))
            }
        }
        "take_replies" => {
            let replies = dispatcher.take_pending_user_replies(req.id);
            Ok(tool_result(
                json!({
                    "owner_id": owner_id,
                    "replies": replies,
                    "count": replies.len(),
                    "hud_session": sock.is_some(),
                }),
                false,
            ))
        }
        "dismiss" | "clear" => {
            let target_id = if req.action == "clear" { None } else { req.id };
            let (bubbles, hud_session) = if let Some(ref sock_path) = sock {
                #[cfg(unix)]
                {
                    match crate::hud_session::dismiss_bubble_owned_at(
                        sock_path,
                        target_id.clone(),
                        Some(owner_id.clone()),
                    ) {
                        Ok(list) => (list, true),
                        Err(err) if err.kind() == std::io::ErrorKind::PermissionDenied => {
                            return Err(error(-32602, err.to_string()));
                        }
                        Err(_) => {
                            let mut store = MCP_BUBBLES.lock().unwrap();
                            store
                                .dismiss_owned(target_id.as_deref(), Some(&owner_id))
                                .map_err(|m| error(-32602, m))?;
                            (store.list(), false)
                        }
                    }
                }
                #[cfg(not(unix))]
                {
                    let _ = sock_path;
                    let mut store = MCP_BUBBLES.lock().unwrap();
                    store
                        .dismiss_owned(target_id.as_deref(), Some(&owner_id))
                        .map_err(|m| error(-32602, m))?;
                    (store.list(), false)
                }
            } else {
                let mut store = MCP_BUBBLES.lock().unwrap();
                store
                    .dismiss_owned(target_id.as_deref(), Some(&owner_id))
                    .map_err(|m| error(-32602, m))?;
                let list = store.list();
                if dispatcher.use_hud_session {
                    crate::overlay::sync_live_bubbles(&list);
                }
                (list, false)
            };
            Ok(tool_result(
                json!({
                    "owner_id": owner_id,
                    "bubbles": bubbles,
                    "count": bubbles.len(),
                    "hud_session": hud_session,
                }),
                false,
            ))
        }
        "list" => {
            let (bubbles, hud_session) = if let Some(ref sock_path) = sock {
                #[cfg(unix)]
                {
                    match crate::hud_session::list_bubbles_at(sock_path) {
                        Ok(list) => (list, true),
                        Err(_) => (MCP_BUBBLES.lock().unwrap().list(), false),
                    }
                }
                #[cfg(not(unix))]
                {
                    let _ = sock_path;
                    (MCP_BUBBLES.lock().unwrap().list(), false)
                }
            } else {
                (MCP_BUBBLES.lock().unwrap().list(), false)
            };
            Ok(tool_result(
                json!({
                    "owner_id": owner_id,
                    "bubbles": bubbles,
                    "count": bubbles.len(),
                    "hud_session": hud_session,
                }),
                false,
            ))
        }
        _ => Err(error(-32602, "Invalid overlay_bubble action")),
    }
}

fn attach_pending_user_replies(
    result: &mut Value,
    replies: Vec<crate::overlay::bubbles::BubbleReply>,
) {
    if replies.is_empty() {
        return;
    }
    if let Some(obj) = result.as_object_mut() {
        if let Some(structured) = obj
            .get_mut("structuredContent")
            .and_then(Value::as_object_mut)
        {
            structured.insert("user_replies".into(), json!(replies));
        }
        if let Some(content) = obj.get_mut("content").and_then(Value::as_array_mut) {
            let summary = replies
                .iter()
                .map(|r| format!("[bubble {}]: {}", r.bubble_id, r.text))
                .collect::<Vec<_>>()
                .join("\n");
            content.push(json!({
                "type": "text",
                "text": format!("User replied via DeskDive bubble:\n{summary}")
            }));
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Act {
    envelope: Option<Envelope>,
    action: Option<McpAction>,
    update: Option<Update>,
    request_id: Option<RequestId>,
    #[serde(default)]
    coordinates: CoordinateSpace,
    #[serde(default)]
    post_action: PostAction,
    #[serde(default)]
    return_observation: bool,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum McpAction {
    Legacy(Action),
    Scoped(ScopedAction),
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
enum ScopedAction {
    BeginTurn {},
    Finish {
        #[serde(with = "crate::decimal")]
        turn_id: u64,
    },
    Hold(HoldSpec),
    // Owner admits a single held group. Both forms require its exact step.
    #[serde(alias = "release_all")]
    Release {
        step: StepRef,
    },
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Annotate {
    envelope: Option<Envelope>,
    base_revision: Option<u64>,
    request_id: Option<RequestId>,
    shapes: Vec<AnnotationShape>,
}

#[derive(Deserialize)]
#[serde(untagged, deny_unknown_fields)]
enum AnnotationShape {
    Absolute(OverlayShape),
    Rectangle {
        normalized_rect: crate::overlay::NormalizedRect,
    },
}

fn params<T: DeserializeOwned>(value: Value) -> Result<T, Value> {
    serde_json::from_value(value).map_err(|err| error(-32602, err.to_string()))
}

/// Canonicalize host `desktop_act` arguments before serde into control types.
///
/// `action` and `update.block` advertise overlapping operations with different
/// names (`key` vs `press_key`, `{secs,nanos}` vs `ms`, hold's `duration_ms`).
/// Models send those spellings in the other slot. Map aliases here so Owner,
/// ActionBlockStep, and host IPC keep a single strict wire form.
fn act_params(args: Value) -> Result<Act, Value> {
    params(canonicalize_act_args(args)?)
}

#[derive(Clone, Copy)]
enum ActSlot {
    /// Internally tagged [`Action`] (`key`, newtype `text`, Duration wait).
    Action,
    /// Internally tagged [`ActionBlockStep`] (`press_key`, `type_text`, `ms`).
    Block,
}

fn canonicalize_act_args(mut args: Value) -> Result<Value, Value> {
    if let Some(action) = args.get_mut("action") {
        canonicalize_step(action, ActSlot::Action)?;
    }
    if let Some(update) = args.get_mut("update") {
        if let Some(ready) = update.get_mut("ready") {
            canonicalize_step(ready, ActSlot::Action)?;
        }
        if let Some(block) = update.get_mut("block").and_then(Value::as_array_mut) {
            for step in block {
                canonicalize_step(step, ActSlot::Block)?;
            }
        }
    }
    Ok(args)
}

fn canonicalize_step(step: &mut Value, slot: ActSlot) -> Result<(), Value> {
    let Some(obj) = step.as_object_mut() else {
        return Ok(());
    };
    match slot {
        ActSlot::Block => {
            alias_field(obj, "key", "press_key");
            alias_field(obj, "text", "type_text");
            wrap_object_text(obj, "type_text");
            wrap_string_chord(obj, "press_key");
        }
        ActSlot::Action => {
            alias_field(obj, "press_key", "key");
            alias_field(obj, "type_text", "text");
            unwrap_newtype_text(obj, "text");
            wrap_string_chord(obj, "key");
        }
    }
    let chord_field = match slot {
        ActSlot::Block => "press_key",
        ActSlot::Action => "key",
    };
    if let Some(body) = obj.get_mut(chord_field).filter(|body| body.is_object()) {
        expand_chord_field(body)?;
    }
    if let Some(body) = obj.get_mut("wait") {
        canonicalize_wait_body(body, slot, false)?;
    }
    if let Some(body) = obj.get_mut("wait_until") {
        canonicalize_wait_body(body, slot, true)?;
    }
    Ok(())
}

fn alias_field(obj: &mut serde_json::Map<String, Value>, from: &str, to: &str) {
    if obj.contains_key(to) {
        return;
    }
    if let Some(body) = obj.remove(from) {
        obj.insert(to.to_string(), body);
    }
}

fn wrap_object_text(obj: &mut serde_json::Map<String, Value>, field: &str) {
    if matches!(obj.get(field), Some(Value::String(_))) {
        let text = obj.remove(field).expect("checked string");
        obj.insert(field.to_string(), json!({"text": text}));
    }
}

fn wrap_string_chord(obj: &mut serde_json::Map<String, Value>, field: &str) {
    if matches!(obj.get(field), Some(Value::String(_))) {
        let chord = obj.remove(field).expect("checked string");
        obj.insert(field.to_string(), json!({"chord": chord}));
    }
}

fn unwrap_newtype_text(obj: &mut serde_json::Map<String, Value>, field: &str) {
    let Some(Value::Object(inner)) = obj.get(field) else {
        return;
    };
    if inner.len() == 1 && inner.contains_key("text") {
        let Value::Object(mut inner) = obj.remove(field).expect("checked object") else {
            return;
        };
        if let Some(text) = inner.remove("text") {
            obj.insert(field.to_string(), text);
        }
    }
}

fn expand_chord_field(body: &mut Value) -> Result<(), Value> {
    let Some(chord) = body.get_mut("chord") else {
        return Ok(());
    };
    *chord = Value::Array(expand_chord(chord)?);
    Ok(())
}

fn expand_chord(chord: &Value) -> Result<Vec<Value>, Value> {
    match chord {
        Value::String(raw) => split_chord_string(raw),
        Value::Array(items) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                match item {
                    Value::String(raw) if raw.contains('+') => out.extend(split_chord_string(raw)?),
                    Value::String(_) => out.push(item.clone()),
                    _ => return Err(error(-32602, "chord items must be strings")),
                }
            }
            if out.is_empty() {
                return Err(error(-32602, "Empty key chord"));
            }
            Ok(out)
        }
        _ => Err(error(
            -32602,
            r#"chord must be a key sequence or a '+' string such as "cmd+space""#,
        )),
    }
}

fn split_chord_string(raw: &str) -> Result<Vec<Value>, Value> {
    let parts: Vec<Value> = raw.split('+').map(|part| json!(part.trim())).collect();
    if parts.is_empty()
        || parts
            .iter()
            .any(|part| part.as_str().is_some_and(str::is_empty))
    {
        return Err(error(-32602, "chord must contain nonblank key names"));
    }
    Ok(parts)
}

fn canonicalize_wait_body(body: &mut Value, slot: ActSlot, wait_until: bool) -> Result<(), Value> {
    let Some(obj) = body.as_object_mut() else {
        return Ok(());
    };
    let millis = take_millis(obj)?;
    let serde_duration = take_serde_duration(obj)?;
    let millis = match (millis, serde_duration) {
        (Some(ms), Some(from_duration)) if ms == from_duration => Some(ms),
        (Some(_), Some(_)) => {
            return Err(error(
                -32602,
                "wait specifies conflicting millisecond and {secs,nanos} durations",
            ));
        }
        (Some(ms), None) | (None, Some(ms)) => Some(ms),
        (None, None) => None,
    };
    let Some(ms) = millis else {
        return Ok(());
    };
    match (slot, wait_until) {
        (ActSlot::Block, _) => {
            obj.insert("ms".into(), json!(ms));
        }
        (ActSlot::Action, false) => {
            let (secs, nanos) = millis_to_secs_nanos(ms);
            obj.insert("secs".into(), json!(secs));
            obj.insert("nanos".into(), json!(nanos));
        }
        (ActSlot::Action, true) => {
            let (secs, nanos) = millis_to_secs_nanos(ms);
            obj.insert("max".into(), json!({"secs": secs, "nanos": nanos}));
        }
    }
    Ok(())
}

fn take_millis(obj: &mut serde_json::Map<String, Value>) -> Result<Option<u64>, Value> {
    let ms = obj.remove("ms");
    let duration_ms = obj.remove("duration_ms");
    match (ms, duration_ms) {
        (Some(a), Some(b)) if a == b => json_millis(&a).map(Some),
        (Some(_), Some(_)) => Err(error(
            -32602,
            "wait specifies conflicting ms and duration_ms",
        )),
        (Some(value), None) | (None, Some(value)) => json_millis(&value).map(Some),
        (None, None) => Ok(None),
    }
}

fn take_serde_duration(obj: &mut serde_json::Map<String, Value>) -> Result<Option<u64>, Value> {
    let secs = obj.remove("secs");
    let nanos = obj.remove("nanos");
    match (secs, nanos) {
        (None, None) => Ok(None),
        (Some(secs), Some(nanos)) => {
            let secs = json_millis(&secs)?;
            let nanos = json_millis(&nanos)?;
            Ok(Some(
                secs.saturating_mul(1000).saturating_add(nanos / 1_000_000),
            ))
        }
        _ => Err(error(-32602, "wait {secs,nanos} must supply both fields")),
    }
}

fn json_millis(value: &Value) -> Result<u64, Value> {
    value
        .as_u64()
        .or_else(|| value.as_i64().filter(|&n| n >= 0).map(|n| n as u64))
        .ok_or_else(|| {
            error(
                -32602,
                "duration must be a nonnegative integer in milliseconds",
            )
        })
}

fn millis_to_secs_nanos(ms: u64) -> (u64, u32) {
    (ms / 1000, ((ms % 1000) * 1_000_000) as u32)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Observe {
    include_image: Option<bool>,
    source: Option<ObservationRef>,
    monitor_id: Option<String>,
    max_size: Option<(u32, u32)>,
    roi: Option<Rect>,
    since_observation_id: Option<u64>,
}

fn capture_params(args: Value) -> Result<Observe, Value> {
    // An explicit null selector must never silently widen a capture.
    if args
        .as_object()
        .is_some_and(|fields| fields.values().any(Value::is_null))
    {
        return Err(error(
            -32602,
            "Omit unused capture options instead of passing null",
        ));
    }
    let request: Observe = params(args)?;
    if request.source.is_some()
        && (request.roi.is_none()
            || request.monitor_id.is_some()
            || request.since_observation_id.is_some())
    {
        return Err(error(
            -32602,
            "A source crop requires only roi and optional max_size",
        ));
    }
    if request
        .monitor_id
        .as_ref()
        .is_some_and(|id| id.trim().is_empty())
        || matches!(request.max_size, Some((0, _) | (_, 0)))
        || request
            .roi
            .is_some_and(|roi| roi.width == 0 || roi.height == 0)
    {
        return Err(error(-32602, "Invalid capture region or size"));
    }
    Ok(request)
}

fn blocked(state: SessionState) -> Value {
    let state = json!(state);
    let message = ERR_MCP_BLOCKED.replacen("{}", state.as_str().unwrap(), 1);
    json!({"code":-32001,"message":message,"data":{"state":state}})
}

fn host_error(err: HostError) -> Value {
    match err {
        HostError::Busy(owner) => control_error(ControlError::Busy(owner)),
        HostError::Blocked(state) => blocked(state),
        HostError::Invalid(message) => error(-32602, message),
        HostError::Control(err) => control_error(err),
        _ => error(-32000, err.to_string()),
    }
}

fn control_error(err: ControlError) -> Value {
    match err {
        ControlError::Busy(owner) => json!({
            "code": -32002,
            "message": "Desktop busy. Retry after the active controller finishes.",
            "data": {"state": "busy", "owner": owner}
        }),
        ControlError::Blocked(state) => blocked(state),
        ControlError::InvalidRoi {
            ref monitor_id,
            bounds,
        } => json!({
            "code": -32602, "message": err.to_string(),
            "data": {"monitor_id":monitor_id, "bounds":bounds}
        }),
        ControlError::InvalidRequest(reason)
        | ControlError::Desktop(DesktopError::InvalidInput(reason)) => error(-32602, reason),
        _ => error(-32000, err.to_string()),
    }
}

fn tool_result(data: Value, failed: bool) -> Value {
    json!({
        "content":[{"type":"text","text":data.to_string()}],
        "structuredContent":data,
        "isError":failed,
    })
}

fn envelope(status: &ControlStatus) -> Envelope {
    Envelope {
        session_id: status.session_id.clone(),
        generation_id: status.generation_id,
        scene_revision: status.scene_revision,
        command_id: format!("mcp-{}", status.next_seq),
        seq: status.next_seq,
        observation_id: status.observation_id,
    }
}

impl Dispatcher<'_> {
    /// Hold observe/act until local input has settled.
    ///
    /// Standalone MCP reports `ready` while the user is still moving the mouse;
    /// `desktop_act` then hits Owner's Ready+recent-physical yield, which pauses,
    /// retires the generation, and returns -32001. Wait here (capped) so status
    /// and actuation agree, and so a retry does not nack as a stale observation.
    async fn wait_for_user_idle_resume(&self, for_actuation: bool) {
        // Standalone MCP sets this. Tests that mock IPC panic on extra status
        // probes, so skip unless the resident HUD path (or an explicit test) is on.
        if !self.use_hud_session {
            return;
        }
        const MAX_WAIT: std::time::Duration = std::time::Duration::from_secs(8);
        let deadline = Instant::now() + MAX_WAIT;
        loop {
            let Ok(status) = self.host.status().await else {
                return;
            };
            let paused_takeover = status.state == SessionState::Paused
                && status.pause_cause == Some(control::PauseCause::PhysicalTakeover);
            let remaining_ms = status.physical_idle_remaining_ms.unwrap_or(0);
            // Observe is read-only: wait only for an actual physical pause so a
            // combined observe+act does not pay the idle window twice.
            if !paused_takeover && (!for_actuation || remaining_ms == 0) {
                return;
            }
            let now = Instant::now();
            if now >= deadline {
                return;
            }
            let slice = std::time::Duration::from_millis(remaining_ms.clamp(50, 200));
            tokio::time::sleep(slice.min(deadline.saturating_duration_since(now))).await;
        }
    }

    async fn call(&self, request: Value) -> Result<Value, Value> {
        let name = request["name"]
            .as_str()
            .ok_or_else(|| error(-32602, "Expected a tool name"))?;
        let args = request
            .get("arguments")
            .cloned()
            .unwrap_or_else(|| json!({}));
        if !args.is_object() {
            return Err(error(-32602, "Expected an arguments object"));
        }
        if matches!(name, "desktop_observe" | "desktop_act") {
            self.wait_for_user_idle_resume(name == "desktop_act").await;
        }
        let _claim = match &self.call_claim_dir {
            Some(dir) if tool_needs_desktop_claim(name) => {
                match CallClaim::acquire(
                    self.call_claim.clone(),
                    self.call_claim_refs.clone(),
                    self.call_claim_serial.clone(),
                    dir,
                    CALL_CLAIM_WAIT,
                    CALL_CLAIM_RETRY,
                )
                .await
                {
                    Ok(claim) => Some(claim),
                    Err(control::ClaimError::Busy(path)) => {
                        return Err(json!({
                            "code": -32002,
                            "message": "Desktop busy: another DeskDive process is using the desktop. Retry this tool call shortly.",
                            "data": {"state": "busy", "lock": path}
                        }));
                    }
                    Err(err) => return Err(error(-32000, err.to_string())),
                }
            }
            _ => None,
        };
        struct HudActivityGuard {
            action: String,
        }
        impl Drop for HudActivityGuard {
            fn drop(&mut self) {
                let _ =
                    crate::hud_session::notify_activity_default(false, Some(self.action.clone()));
            }
        }
        let mut _hud_guard: Option<HudActivityGuard> = None;
        if _claim.is_some() || (self.call_claim_dir.is_none() && tool_needs_desktop_claim(name)) {
            let action = crate::overlay::hud_control::mcp_short_action_label(name, &args);
            let resident_ready = self.use_hud_session
                && crate::hud_session::ensure_running().is_some()
                && crate::hud_session::notify_activity_default(true, Some(action.clone()))
                    .is_some();
            let _ = self.publish_active_model(true);
            if resident_ready {
                _hud_guard = Some(HudActivityGuard { action });
            } else {
                // Fallback: show local Control HUD once a real desktop/overlay call arrives (no-op when headless).
                crate::overlay::ensure_live_hud_visible();
            }
        }
        let skip_reply_piggyback = name == "overlay_bubble"
            && matches!(
                args.get("action").and_then(Value::as_str),
                Some("take_replies" | "wait_reply")
            );
        let mut result = match name {
            "session_status" if args.get("get_result").is_some() => {
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct Lookup {
                    get_result: RequestId,
                }
                let request_id = params::<Lookup>(args)?.get_result;
                let (_, session) = self.read(false).await?;
                let client = session.client().await?;
                session
                    .result(
                        ExternalRequest::GetResult { client, request_id },
                        request_id,
                        false,
                    )
                    .await
            }
            "session_status" if args.get("take_command").is_some() => {
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct Take {
                    take_command: bool,
                    request_id: RequestId,
                }
                let Take {
                    take_command,
                    request_id,
                } = params(args)?;
                if !take_command {
                    return Err(error(-32602, "Expected take_command=true"));
                }
                let session = self.current().await?;
                let client = session.client().await?;
                session
                    .result(
                        ExternalRequest::TakeCommand { client, request_id },
                        request_id,
                        false,
                    )
                    .await
            }
            "session_status" | "session_stop" | "session_resume" => {
                if args != json!({}) {
                    return Err(error(-32602, "This tool takes no arguments"));
                }
                if name == "session_stop" {
                    self.host.stop().await.map_err(host_error)?;
                    if self.use_hud_session {
                        let _ = crate::hud_session::revoke_default();
                    }
                }
                let (status, session) = self.read(name == "session_status").await?;
                // A remote read never clears a physical pause.
                if name == "session_resume" && control::blocked(status.state) {
                    return Err(blocked(status.state));
                }
                let mut data = json!(status);
                if name == "session_status"
                    && let Some(caps) = session.status_capabilities().await.map_err(host_error)?
                {
                    // A blocked Owner cannot negotiate crop or semantic access.
                    // Keep its client identity, but probe again on the first resumed read.
                    *session.read_caps.lock().unwrap() = (!control::blocked(status.state))
                        .then_some((caps.client_scope, caps.operations));
                    data["host_capabilities"] = json!(caps);
                }
                if name == "session_status"
                    && let Some(pin_summary) = crate::control::pin::active_summary()
                {
                    data["pin"] = json!(pin_summary);
                }
                Ok(tool_result(data, false))
            }
            "desktop_observe" => self.observe(capture_params(args)?).await,
            "desktop_read_page" => handle_mcp_read_page(args).await,
            "desktop_act" => self.act(act_params(args)?).await,
            "overlay_annotate" => self.annotate(params(args)?).await,
            "overlay_agent_note" => handle_mcp_agent_note(args),
            "overlay_teleprompter" => handle_mcp_teleprompter(args),
            "overlay_window_attention" => handle_mcp_window_attention(args, self.use_hud_session),
            "overlay_bubble" => handle_mcp_bubble(self, args).await,
            "hud_progress" => handle_mcp_hud_progress(self, args),
            _ => Err(error(-32602, "Unknown tool")),
        }?;
        if !skip_reply_piggyback
            && self
                .has_pushed_bubble
                .load(std::sync::atomic::Ordering::Relaxed)
        {
            let replies = self.take_pending_user_replies(None);
            attach_pending_user_replies(&mut result, replies);
        }
        Ok(result)
    }
}

impl ClientSession<'_> {
    async fn client(&self) -> Result<ClientId, Value> {
        self.capabilities()
            .await
            .map_err(host_error)?
            .map(|caps| caps.client_scope)
            .ok_or_else(|| {
                host_error(HostError::Unavailable(
                    "External operations unsupported".into(),
                ))
            })
    }

    async fn external(&self, request: ExternalRequest) -> Result<ExternalReply, Value> {
        let host = self
            .host
            .external()
            .ok_or_else(|| error(-32000, "External operations unsupported"))?;
        let read = matches!(
            request,
            ExternalRequest::Observe { .. } | ExternalRequest::Crop { .. }
        );
        let sent = Instant::now();
        let reply = host.request(request).await;
        // Owner renews at observation access, before capture, crop or traversal can fail.
        let renewed = match &reply {
            Ok(_) => true,
            Err(
                HostError::Io(_)
                | HostError::ProtocolMismatch(_)
                | HostError::Blocked(_)
                | HostError::Control(ControlError::Blocked(_) | ControlError::Unavailable),
            ) => false,
            Err(_) => read,
        };
        if renewed {
            // An expired registration also returns ResultUnavailable on lookup.
            let mut last = self.last_activity.lock().unwrap();
            if sent.duration_since(*last) < control::REGISTRATION_TIMEOUT {
                *last = (*last).max(sent);
            }
        }
        reply.map_err(host_error)
    }
}

impl Dispatcher<'_> {
    async fn status(&self) -> Result<(ControlStatus, Arc<ClientSession<'_>>), Value> {
        let (status, session) = self.read(false).await?;
        if control::blocked(status.state) {
            return Err(blocked(status.state));
        }
        Ok((status, session))
    }

    async fn observe(&self, request: Observe) -> Result<Value, Value> {
        let include_image = request.include_image.unwrap_or(true);
        let observe = |client| ExternalRequest::Observe {
            client,
            include_image,
            monitor_id: request.monitor_id.clone(),
            roi: request.roi,
            max_size: request.max_size,
            since_observation_id: request.since_observation_id,
        };
        // Selectors are independent of registration. Reject before any host I/O.
        observe(ClientId(uuid::Uuid::nil()))
            .validate_selectors()
            .map_err(host_error)?;
        // A legacy daemon cannot negotiate external operations in any Session.
        if !include_image
            && self
                .session
                .lock()
                .unwrap()
                .as_ref()
                .is_some_and(|s| matches!(s.registration.get(), Some(None)))
        {
            return Err(host_error(HostError::Unavailable(
                "semantic_only unavailable".into(),
            )));
        }
        let (status, session) = self.read(true).await?;
        if control::blocked(status.state) {
            return Err(blocked(status.state));
        }
        let caps = session.read_capabilities().await.map_err(host_error)?;
        if !include_image {
            let (client, _) = caps.filter(|(_, ops)| ops.semantic_only).ok_or_else(|| {
                host_error(HostError::Unavailable("semantic_only unavailable".into()))
            })?;
            return match session.external(observe(client)).await? {
                ExternalReply::Semantic(snapshot) => {
                    Ok(tool_result(json!({"semantic":snapshot}), false))
                }
                _ => Err(error(-32000, "Expected a semantic snapshot")),
            };
        }

        let (result, viewport) = if let Some((client, ops)) = caps {
            let operation = if let (Some(source), Some(roi)) = (request.source, request.roi) {
                if !ops.crop {
                    return Err(error(-32000, "Crop unavailable"));
                }
                ExternalRequest::Crop {
                    client,
                    source,
                    roi,
                    max_size: request.max_size,
                }
            } else {
                observe(client)
            };
            let ExternalReply::Image { result, viewport } = session.external(operation).await?
            else {
                return Err(error(-32000, "Expected a desktop image"));
            };
            (result, Some(viewport))
        } else {
            if request.source.is_some() {
                return Err(error(-32000, "Crop unavailable"));
            }
            let capture = CaptureRequest {
                monitor_id: request.monitor_id.clone(),
                max_size: request.max_size,
            };
            let since = session
                .views
                .lock()
                .unwrap()
                .last
                .as_ref()
                .filter(|view| {
                    request.since_observation_id == Some(view.id)
                        && status.observation_id == Some(view.id)
                })
                .and_then(|view| view.token.clone());
            (
                self.host
                    .observe_since(capture, request.roi, since)
                    .await
                    .map_err(host_error)?,
                None,
            )
        };
        let mut header = envelope(&status);
        match result {
            ObserveResult::Full(mut obs) => {
                let id = obs.observation_id;
                let bounds = obs.bounds;
                let cropped = request.roi.is_some_and(|roi| roi != obs.bounds);
                let token = obs.take_observe_token();
                let monitor_id = token
                    .as_ref()
                    .and_then(|t| t.monitor_id.clone())
                    .or(request.monitor_id);
                let (mut meta, image) = encode_observation(obs).await?;
                header.observation_id = Some(id);
                meta["monitor_id"] = json!(monitor_id);
                meta["max_size"] = json!(request.max_size);
                meta["roi"] = json!(request.roi);
                meta["envelope"] = json!(header);
                if let Some(viewport) = &viewport {
                    meta["viewport"] = json!(viewport);
                }
                if let Some(pin_summary) = crate::control::pin::active_summary() {
                    #[cfg(target_os = "macos")]
                    let live_windows = crate::desktop::macos::screen::live_pinned_window_bounds();
                    #[cfg(not(target_os = "macos"))]
                    let live_windows: Vec<
                        crate::control::pin::PinnedWindowBounds,
                    > = Vec::new();
                    meta["pin"] = json!({
                        "summary": pin_summary,
                        "live_windows": live_windows,
                    });
                }
                session.views.lock().unwrap().last = Some(SentView {
                    bounds,
                    id,
                    token,
                    source: viewport.map(|v| v.source),
                    cropped,
                });
                Ok(image_result(meta, image))
            }
            ObserveResult::Unchanged { observation_id, .. } => {
                let mut views = session.views.lock().unwrap();
                let view = views
                    .last
                    .as_mut()
                    .filter(|v| Some(v.id) == request.since_observation_id)
                    .ok_or_else(|| error(-32603, "Missing comparison token"))?;
                view.id = observation_id;
                header.observation_id = Some(observation_id);
                let mut meta =
                    json!({"status":"unchanged","observation_id":observation_id,"envelope":header});
                if let Some(viewport) = viewport {
                    meta["viewport"] = json!(viewport);
                    view.source = Some(viewport.source);
                }
                Ok(tool_result(meta, false))
            }
        }
    }
}

impl ClientSession<'_> {
    fn implicit(&self, status: &ControlStatus) -> Envelope {
        let mut header = envelope(status);
        let mut views = self.views.lock().unwrap();
        if let Some(view) = views.last.as_ref() {
            if status.observation_id == Some(view.id) {
                header.observation_id = Some(view.id);
            } else {
                // A physical-idle yield retires observation_id. Reusing the
                // cached view mixes a new generation with a stale frame and
                // nacks as "Stale observation" on every retry.
                views.last = None;
                header.observation_id = status.observation_id;
            }
        }
        header
    }

    fn source(
        &self,
        id: RequestId,
        header: Option<&Envelope>,
        status: &ControlStatus,
    ) -> Result<ObservationRef, Value> {
        if header.is_some_and(|h| {
            h.session_id != status.session_id
                || h.generation_id != status.generation_id
                || h.scene_revision != status.scene_revision
        }) {
            return Err(error(-32602, "stale_context"));
        }
        let explicit = header.and_then(|h| h.observation_id);
        let mut views = self.views.lock().unwrap();
        // Resolve an omitted source once. Owner still compares the complete
        // canonical mutation and alone decides whether this is a replay.
        let prior = views.sources.iter().find(|(key, _)| *key == id);
        if let Some((_, source)) = prior
            && explicit.is_none_or(|n| n == source.observation_id.get())
        {
            return Ok(*source);
        }
        let source = views
            .last
            .as_ref()
            .filter(|view| explicit.is_none_or(|n| n == view.id))
            .and_then(|view| view.source)
            .ok_or_else(|| error(-32602, "Observe before a scoped action"))?;
        if prior.is_none() {
            if views.sources.len() == crate::host::MAX_REQUEST_RECORDS {
                views.sources.pop_front();
            }
            views.sources.push_back((id, source));
        }
        Ok(source)
    }
}

impl Dispatcher<'_> {
    async fn act(&self, act: Act) -> Result<Value, Value> {
        let options = SubmitOptions {
            post_action: act.post_action,
            return_observation: act.return_observation,
        };
        let action = match (act.action, act.update) {
            (Some(McpAction::Legacy(action)), None) => {
                ExternalAction::Update(Update::Ready(action))
            }
            (
                None,
                Some(
                    update @ (Update::Ready(_) | Update::SemanticAction { .. } | Update::Block(_)),
                ),
            ) => ExternalAction::Update(update),
            (Some(McpAction::Scoped(command)), None) if options == SubmitOptions::default() => {
                if let ScopedAction::Hold(hold) = command {
                    ExternalAction::Hold(hold)
                } else {
                    if act.envelope.is_some()
                        || act.coordinates != CoordinateSpace::SourceNormalized
                    {
                        return Err(error(-32602, "Unexpected action coordinates or envelope"));
                    }
                    let request_id = act
                        .request_id
                        .ok_or_else(|| error(-32602, "Missing request_id"))?;
                    let session = self.current().await?;
                    let client = session.client().await?;
                    let request = match command {
                        ScopedAction::BeginTurn {} => {
                            ExternalRequest::BeginTurn { client, request_id }
                        }
                        ScopedAction::Finish { turn_id } => ExternalRequest::Finish {
                            client,
                            request_id,
                            turn_id,
                        },
                        ScopedAction::Release { step } => ExternalRequest::Release {
                            client,
                            request_id,
                            step,
                        },
                        ScopedAction::Hold(_) => unreachable!(),
                    };
                    return session.result(request, request_id, false).await;
                }
            }
            _ => return Err(error(-32602, "Provide one action or semantic update")),
        };
        if let ExternalAction::Update(update) = &action {
            control::ControlValidation::update(update).map_err(control_error)?;
            options
                .validate(Some(GrantOwner::Mcp), update)
                .map_err(host_error)?;
        }
        let (status, session) = self.status().await?;
        if act.return_observation
            && session
                .views
                .lock()
                .unwrap()
                .last
                .as_ref()
                .is_some_and(|v| v.cropped)
        {
            return Err(error(
                -32602,
                "After a crop, omit return_observation and use desktop_observe with roi.",
            ));
        }
        if let Some(request_id) = act.request_id {
            let observation = session.source(request_id, act.envelope.as_ref(), &status)?;
            let client = session.client().await?;
            let action = ActRequest {
                observation,
                coordinates: act.coordinates,
                action,
                options,
            };
            return session
                .result(
                    ExternalRequest::Act {
                        client,
                        request_id,
                        action,
                    },
                    request_id,
                    options.return_observation,
                )
                .await;
        }
        let ExternalAction::Update(update) = action else {
            return Err(error(-32602, "Missing request_id"));
        };
        if act.coordinates != CoordinateSpace::SourceNormalized {
            return Err(error(-32602, "View coordinates require request_id"));
        }
        let header = act.envelope.unwrap_or_else(|| session.implicit(&status));
        let reply = self
            .host
            .submit_with_options(Some(GrantOwner::Mcp), header, update, options)
            .await
            .map_err(host_error)?;
        submission_result(reply, options.return_observation, &session.views).await
    }

    async fn annotate(&self, annotation: Annotate) -> Result<Value, Value> {
        let (status, session) = self.status().await?;
        let base_revision = annotation.base_revision.unwrap_or_else(|| {
            annotation
                .envelope
                .as_ref()
                .map_or(status.scene_revision, |h| h.scene_revision)
        });
        let update = Update::SceneDelta {
            base_revision,
            changes: annotation
                .shapes
                .into_iter()
                .map(|shape| match shape {
                    AnnotationShape::Absolute(shape) => Ok(shape),
                    AnnotationShape::Rectangle { normalized_rect } => {
                        let views = session.views.lock().unwrap();
                        let source = views
                            .last
                            .as_ref()
                            .filter(|v| {
                                annotation
                                    .envelope
                                    .as_ref()
                                    .and_then(|e| e.observation_id)
                                    .is_none_or(|id| id == v.id)
                            })
                            .ok_or_else(|| error(-32602, "stale_context"))?;
                        normalized_rect
                            .resolve(source.bounds)
                            .map_err(|_| error(-32602, "invalid_request"))
                    }
                })
                .collect::<Result<_, _>>()?,
        };
        control::ControlValidation::update(&update).map_err(control_error)?;
        if let Some(request_id) = annotation.request_id {
            if base_revision != status.scene_revision {
                return Err(error(-32602, "stale_context"));
            }
            let observation = session.source(request_id, annotation.envelope.as_ref(), &status)?;
            let client = session.client().await?;
            let Update::SceneDelta { changes, .. } = update else {
                unreachable!()
            };
            let annotation = AnnotationRequest {
                observation,
                coordinates: CoordinateSpace::SourceNormalized,
                changes,
            };
            return session
                .result(
                    ExternalRequest::Annotate {
                        client,
                        request_id,
                        annotation,
                    },
                    request_id,
                    false,
                )
                .await;
        }
        // Legacy scene deltas retain Session ownership across MCP connections.
        // Owner treats them as read-only and never acquires an execution grant.
        let header = annotation
            .envelope
            .unwrap_or_else(|| session.implicit(&status));
        let outcome = self
            .host
            .submit(None, header, update)
            .await
            .map_err(host_error)?;
        submission_result(
            SubmitReply {
                outcome,
                observation: None,
            },
            false,
            &session.views,
        )
        .await
    }
}

impl ClientSession<'_> {
    async fn result(
        &self,
        request: ExternalRequest,
        request_id: RequestId,
        inline: bool,
    ) -> Result<Value, Value> {
        let ExternalReply::Result(state) = self.external(request).await? else {
            return Err(error(-32000, "Expected a request result"));
        };
        match state {
            RequestState::Submitted(reply) => submission_result(*reply, inline, &self.views).await,
            RequestState::Refused(
                code @ (control::RefusalCode::ConfirmationUnavailable
                | control::RefusalCode::PinDenied),
            ) => {
                let mut data = control::ResultMsg::Failed(code.label().into()).wire_payload();
                data["request_id"] = json!(request_id);
                data["state"] = json!(state);
                Ok(tool_result(data, true))
            }
            state => Ok(tool_result(
                json!({"request_id":request_id,"state":state}),
                matches!(state, RequestState::Refused(_)),
            )),
        }
    }
}

async fn submission_result(
    reply: SubmitReply,
    return_observation: bool,
    views: &Mutex<ClientViews>,
) -> Result<Value, Value> {
    let data = match reply.outcome {
        SubmissionOutcome::Applied {
            receipt,
            verification,
        } => {
            let mut data = match &verification {
                Assessment::NotRequested => json!({"status":"executed"}),
                Assessment::Evidence(verdict) => {
                    json!({"status":"verified", "verdict":verdict, "elapsed_ms":receipt.execution_ms})
                }
                Assessment::Unavailable(reason) => {
                    json!({"status":"applied_unverified","reason":reason,"retryable":false})
                }
            };
            data["observation_id"] = json!(receipt.observation_id);
            data["timings"] = json!({
                "queued_ms":receipt.queued_ms,
                "grounding_ms":receipt.grounding_ms,
                "execution_ms":receipt.execution_ms
            });
            if return_observation {
                if let Some(observation) = reply.observation {
                    let id = observation.observation_id;
                    let bounds = observation.bounds;
                    if let Ok((meta, image)) = encode_observation(observation).await {
                        let mut views = views.lock().unwrap();
                        let source =
                            views
                                .last
                                .as_ref()
                                .and_then(|view| view.source)
                                .and_then(|old| {
                                    Some(ObservationRef {
                                        surface_id: old.surface_id,
                                        observation_id: id.try_into().ok()?,
                                    })
                                });
                        views.last = Some(SentView {
                            bounds,
                            id,
                            source,
                            token: None,
                            cropped: false,
                        });
                        data["observation"] = meta;
                        return Ok(image_result(data, image));
                    }
                }
                // Losing the image cannot invalidate an applied receipt or verdict.
                if verification == Assessment::NotRequested {
                    data["status"] = json!("applied_unverified");
                    data["verification"] = json!(verification);
                }
                data["observation_error"] = json!("Post-action observation unavailable");
                data["retryable"] = json!(false);
            }
            data
        }
        SubmissionOutcome::Planned(plan) => {
            let mut data = json!(plan);
            data["status"] = json!("planned");
            data["executed"] = json!(false);
            data
        }
        SubmissionOutcome::Block(outcome) => {
            let planned = matches!(outcome, control::BlockOutcome::Planned { .. });
            let completed = matches!(outcome, control::BlockOutcome::Completed { .. });
            let aborted = matches!(outcome, control::BlockOutcome::Aborted { .. });
            let mut data = control::ResultMsg::Block(outcome).wire_payload();
            if planned {
                data["executed"] = json!(false);
            }
            if return_observation && completed {
                if let Some(observation) = reply.observation {
                    let id = observation.observation_id;
                    let bounds = observation.bounds;
                    if let Ok((meta, image)) = encode_observation(observation).await {
                        let mut views = views.lock().unwrap();
                        let source =
                            views
                                .last
                                .as_ref()
                                .and_then(|view| view.source)
                                .and_then(|old| {
                                    Some(ObservationRef {
                                        surface_id: old.surface_id,
                                        observation_id: id.try_into().ok()?,
                                    })
                                });
                        views.last = Some(SentView {
                            bounds,
                            id,
                            source,
                            token: None,
                            cropped: false,
                        });
                        data["observation"] = meta;
                        return Ok(image_result(data, image));
                    }
                }
                data["observation_error"] = json!("Post-action observation unavailable");
                data["retryable"] = json!(false);
            } else {
                // Block steps clear Owner::client_observation as they re-anchor between
                // steps; clear the cached MCP view so subsequent implicit acts use the
                // live status.observation_id instead of a pre-block observation ID.
                views.lock().unwrap().last = None;
            }
            return Ok(tool_result(data, aborted));
        }
        SubmissionOutcome::Reviewing(ReviewId(id)) => json!({
            "status":"reviewing","review_id":id,"reason":"Awaiting confirmation on the desktop"
        }),
        SubmissionOutcome::Rejected(rejection) => {
            return match rejection {
                Rejection::Busy(owner) => Err(host_error(HostError::Busy(owner))),
                Rejection::Blocked(state) => Err(blocked(state)),
                Rejection::Nack {
                    reason,
                    current_generation,
                    current_revision,
                } => Ok(tool_result(
                    json!({"status":"nack","reason":reason,"current_generation":current_generation,"current_revision":current_revision}),
                    true,
                )),
                Rejection::Failed(reason) => Ok(tool_result(
                    control::ResultMsg::Failed(reason).wire_payload(),
                    true,
                )),
                Rejection::Invalid(message) => Err(error(-32602, message)),
            };
        }
    };
    Ok(tool_result(data, false))
}

// One delivered baseline per client plus bounded references for retries.
// Never retain a screenshot or borrow another recipient's history.
#[derive(Default)]
struct ClientViews {
    last: Option<SentView>,
    sources: VecDeque<(RequestId, ObservationRef)>,
}

struct SentView {
    bounds: crate::desktop::Rect,
    source: Option<ObservationRef>,
    id: u64,
    token: Option<ObserveToken>,
    cropped: bool,
}

async fn encode_observation(observation: HostObservation) -> Result<(Value, String), Value> {
    let image = observation.image;
    let ((width, height), data) = tokio::task::spawn_blocking(move || {
        let dimensions = ImageReader::with_format(std::io::Cursor::new(&image), ImageFormat::Jpeg)
            .into_dimensions()?;
        Ok::<_, image::ImageError>((dimensions, STANDARD.encode(image)))
    })
    .await
    .map_err(|_| error(-32603, "Image encoder unavailable"))?
    .map_err(|err| error(-32603, err.to_string()))?;
    let meta = json!({
        "bounds": observation.bounds,
        "monitors": observation.monitors,
        "active_window": observation.active_window,
        "pointer": observation.pointer,
        "width": width,
        "height": height,
        "observation_id": observation.observation_id,
    });
    Ok((meta, data))
}

fn image_result(meta: Value, data: String) -> Value {
    // Clients such as Codex CLI drop the sibling image if structuredContent is present.
    json!({
        "content": [
            {"type": "text", "text": meta.to_string()},
            {"type": "image", "mimeType": "image/jpeg", "data": data},
        ],
        "isError": false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::local::test_host;

    fn tool(id: u64, name: &str, args: Value) -> Value {
        json!({"jsonrpc":"2.0", "id":id, "method":"tools/call", "params":{"name":name, "arguments":args}})
    }

    #[tokio::test]
    async fn view_coordinate_action_and_get_result_dispatch_only_once() {
        let (host, desktop) = test_host().await;
        let dispatcher = Dispatcher::new(&host);
        let response = dispatcher
            .dispatch(tool(
                1,
                "desktop_observe",
                json!({
                    "roi":{"x":-15,"y":5,"width":30,"height":10},"max_size":[15,5]
                }),
            ))
            .await
            .unwrap();
        let meta: Value =
            serde_json::from_str(response["result"]["content"][0]["text"].as_str().unwrap())
                .unwrap();
        let act = tool(
            2,
            "desktop_act",
            json!({
                "request_id":"1", "coordinates":{"view_normalized":meta["viewport"]["view_id"]},
                "action":{"move":{"target":{"point":{"x":0.0,"y":0.0}}}}, "post_action":"client_managed"
            }),
        );
        let applied = dispatcher.dispatch(act.clone()).await.unwrap();
        assert_eq!(applied["result"]["isError"], false, "{applied}");
        let next = dispatcher
            .dispatch(tool(4, "desktop_observe", json!({})))
            .await
            .unwrap();
        assert_eq!(next["result"]["isError"], false);
        assert_eq!(dispatcher.dispatch(act).await.unwrap(), applied);
        let lookup = dispatcher
            .dispatch(tool(3, "session_status", json!({"get_result":"1"})))
            .await
            .unwrap();
        assert_eq!(lookup["result"], applied["result"]);
        let recorded = desktop.recorded();
        let [crate::desktop::Primitive::Move { point }] = recorded.as_slice() else {
            panic!("{recorded:?}")
        };
        assert_eq!(
            point.to_pixel(desktop.observations()[0].bounds).unwrap(),
            (-15, 5)
        );
        dispatcher.retire().await;
        host.stop().await.unwrap();
    }

    #[tokio::test]
    async fn semantic_selectors_reject_before_ipc_and_unsupported_reads_preserve_the_crop() {
        struct NoRequests;
        impl DaemonIpc for NoRequests {
            fn request(
                &self,
                _: crate::daemon::IpcRequest,
            ) -> futures::future::BoxFuture<'_, io::Result<crate::daemon::IpcResponse>>
            {
                panic!("invalid selector reached the daemon")
            }
        }
        let ipc = IpcHost::new(Arc::new(NoRequests));
        let roi = json!({"x":-10,"y":0,"width":20,"height":20});
        for mut args in [
            json!({"roi":roi}),
            json!({"max_size":[10,10]}),
            json!({"monitor_id":"left"}),
            json!({"since_observation_id":1}),
        ] {
            args["include_image"] = false.into();
            let reply = Dispatcher::new(&ipc)
                .dispatch(tool(1, "desktop_observe", args))
                .await
                .unwrap();
            assert_eq!(reply["error"]["code"], -32602);
        }
        let (host, driver) = test_host().await;
        let dispatcher = Dispatcher::new(&host);
        let status = dispatcher
            .dispatch(tool(1, "session_status", json!({})))
            .await
            .unwrap();
        let ops = &status["result"]["structuredContent"]["host_capabilities"]["operations"];
        assert!(ops["semantic_only"].is_boolean());
        let image = dispatcher
            .dispatch(tool(2, "desktop_observe", json!({"roi":roi})))
            .await
            .unwrap();
        let meta: Value =
            serde_json::from_str(image["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(meta["viewport"]["delivered_raster"], json!([20, 20]));
        if ops["semantic_only"] == false {
            let result = dispatcher
                .dispatch(tool(3, "desktop_observe", json!({"include_image": false})))
                .await
                .unwrap();
            assert_eq!(result["error"]["code"], -32000);
        }
        let act = dispatcher.dispatch(tool(4, "desktop_act", json!({
            "action":{"move":{"target":{"point":{"x":0.1,"y":0.1}}}}, "return_observation":true
        }))).await.unwrap();
        assert_eq!(act["error"]["code"], -32602);
        assert_eq!(driver.observations().len(), 1);
        assert!(driver.recorded().is_empty());
        dispatcher.retire().await;
        host.stop().await.unwrap();
    }

    #[tokio::test]
    async fn lookup_and_release_pass_an_unfinished_hold_on_the_same_pipe() {
        use tokio::time::{Duration, timeout};

        let (host, driver) = test_host().await;
        let (client, server) = io::duplex(8192);
        let (read, write) = io::split(server);
        let task = tokio::spawn(serve_rw(
            host.control().clone(),
            BufReader::new(read),
            write,
        ));
        let (read, mut write) = io::split(client);
        let mut lines = BufReader::new(read).lines();
        let read = async |lines: &mut io::Lines<BufReader<io::ReadHalf<io::DuplexStream>>>| {
            let line = timeout(Duration::from_millis(500), lines.next_line())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            serde_json::from_str::<Value>(&line).unwrap()
        };
        write_response(
            &mut write,
            tool(
                1,
                "desktop_act",
                json!({"action":{"begin_turn":{}}, "request_id":"1"}),
            ),
        )
        .await
        .unwrap();
        let begin = read(&mut lines).await;
        assert!(
            begin["result"]["structuredContent"]["state"]["begun"].is_object(),
            "{begin}"
        );
        write_response(&mut write, tool(2, "desktop_observe", json!({})))
            .await
            .unwrap();
        assert_eq!(read(&mut lines).await["result"]["isError"], false);
        write_response(&mut write, tool(3, "desktop_act", json!({
            "request_id":"2", "action":{"hold":{"duration_ms":1000,"inputs":{"keys":{"keys":["a"]}}}}
        }))).await.unwrap();
        timeout(Duration::from_millis(500), async {
            while driver.held_keys().is_empty() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        write_response(
            &mut write,
            tool(4, "session_status", json!({"get_result":"2"})),
        )
        .await
        .unwrap();
        let state = read(&mut lines).await;
        assert_eq!(state["id"], 4, "{state}");
        let step = &state["result"]["structuredContent"]["state"]["in_flight"];
        assert!(step["proposal_id"].is_string(), "{state}");
        write_response(
            &mut write,
            tool(
                5,
                "desktop_act",
                json!({
                    "request_id":"3","action":{"release":{"step":step}}
                }),
            ),
        )
        .await
        .unwrap();
        let release = read(&mut lines).await;
        assert_eq!(
            release["result"]["structuredContent"]["state"], "completed",
            "{release}"
        );
        assert_eq!(read(&mut lines).await["id"], 3);
        assert!(driver.held_keys().is_empty());
        write.shutdown().await.unwrap();
        task.await.unwrap().unwrap();
        host.stop().await.unwrap();
    }

    fn contains_key(value: &Value, needle: &str) -> bool {
        match value {
            Value::Object(map) => {
                map.contains_key(needle) || map.values().any(|entry| contains_key(entry, needle))
            }
            Value::Array(items) => items.iter().any(|entry| contains_key(entry, needle)),
            _ => false,
        }
    }

    #[test]
    fn tool_schemas_avoid_one_of_and_keep_action_wire_compatibility() {
        let list = tools();
        let act = list
            .as_array()
            .unwrap()
            .iter()
            .find(|tool| tool["name"] == "desktop_act")
            .unwrap();
        let until = &act["inputSchema"]["properties"]["update"]["properties"]["block"]["items"]["properties"]
            ["wait_until"]["properties"]["until"];
        assert!(until.get("oneOf").is_some());
        let mut stripped = list.clone();
        stripped
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .for_each(|tool| {
                if tool["name"] == "desktop_act" {
                    tool["inputSchema"]["properties"]["update"]["properties"]["block"]["items"]
                    ["properties"]["wait_until"]["properties"]
                    .as_object_mut()
                    .unwrap()
                    .remove("until");
                }
            });
        assert!(
            !contains_key(&stripped, "oneOf"),
            "oneOf is reserved for wait_until.until"
        );
        let action = &act["inputSchema"]["properties"]["action"];
        assert_eq!(action["type"], "object");
        let props = action["properties"].as_object().unwrap();
        for key in [
            "text", "key", "click", "move", "drag", "scroll", "inspect", "wait", "circle", "box",
            "arrow", "label",
        ] {
            assert!(props.contains_key(key), "missing action schema key {key}");
        }
        assert_eq!(props["click"]["properties"]["button"]["type"], "string");
        assert!(
            params::<Act>(json!({
                "action": {
                    "click": {
                        "target": {"point": {"x": 0.5, "y": 0.5}},
                        "button": "left",
                        "count": 1
                    }
                }
            }))
            .is_ok()
        );
        assert!(
            params::<Act>(json!({
                "action": {
                    "circle": {"center": {"x": 0.25, "y": 0.25}, "radius_px": 10.0}
                }
            }))
            .is_ok()
        );
        assert!(params::<Act>(json!({"action": "stop"})).is_ok());
        assert!(params::<Act>(json!({"action": "clear"})).is_ok());
        let block = &act["inputSchema"]["properties"]["update"]["properties"]["block"]["items"]["properties"];
        for alias in ["key", "press_key", "text", "type_text"] {
            assert!(block.get(alias).is_some(), "missing block alias {alias}");
        }
        assert_eq!(
            block["press_key"]["properties"]["chord"]["type"],
            json!(["array", "string"])
        );
        assert!(block["wait"]["properties"]["duration_ms"].is_object());
        assert!(block["wait_until"]["properties"]["duration_ms"].is_object());
    }

    #[test]
    fn control_block_serde_rejects_host_aliases_that_mcp_canonicalizes() {
        use crate::control::{ActionBlock, ActionBlockStep};

        let key = json!([{"key":{"chord":["Command","Space"]}}]);
        let chord = json!([{"press_key":{"chord":"cmd+space"}}]);
        let wait = json!([{"wait":{"duration_ms":1}}]);
        assert!(
            serde_json::from_value::<ActionBlock>(key.clone())
                .unwrap_err()
                .to_string()
                .contains("unknown variant `key`"),
            "ActionBlockStep must stay strict so host IPC does not grow aliases"
        );
        assert!(
            serde_json::from_value::<ActionBlock>(chord.clone())
                .unwrap_err()
                .to_string()
                .contains("expected a sequence"),
            "{}",
            serde_json::from_value::<ActionBlock>(chord.clone()).unwrap_err()
        );
        assert!(
            serde_json::from_value::<ActionBlock>(wait.clone())
                .unwrap_err()
                .to_string()
                .contains("duration_ms"),
            "{}",
            serde_json::from_value::<ActionBlock>(wait.clone()).unwrap_err()
        );

        let parsed = |steps: Value| {
            let act = act_params(json!({"update":{"block":steps}})).unwrap();
            match act.update {
                Some(Update::Block(block)) => block.into_steps(),
                other => panic!("{other:?}"),
            }
        };
        assert_eq!(
            parsed(key),
            vec![ActionBlockStep::PressKey {
                chord: vec!["Command".into(), "Space".into()]
            }]
        );
        assert_eq!(
            parsed(chord),
            vec![ActionBlockStep::PressKey {
                chord: vec!["cmd".into(), "space".into()]
            }]
        );
        assert_eq!(parsed(wait), vec![ActionBlockStep::Wait { ms: 1 }]);
        assert_eq!(
            parsed(json!([
                {"key":{"chord":"cmd+space"}},
                {"wait":{"duration_ms":1}},
                {"wait_until":{"duration_ms":2,"until":"focus_changed"}}
            ])),
            vec![
                ActionBlockStep::PressKey {
                    chord: vec!["cmd".into(), "space".into()]
                },
                ActionBlockStep::Wait { ms: 1 },
                ActionBlockStep::WaitUntil {
                    ms: 2,
                    until: crate::control::WaitCondition::FocusChanged,
                }
            ]
        );
        assert!(act_params(json!({"update":{"block":[{"key":{"chord":"cmd+"}}]}})).is_err());
        assert!(
            act_params(json!({"update":{"block":[{"wait":{"ms":1,"duration_ms":2}}]}})).is_err()
        );
        assert!(act_params(json!({"update":{"block":[{"hold":{"duration_ms":1}}]}})).is_err());
        let action = act_params(json!({"action":{"press_key":{"chord":"cmd+space"}}})).unwrap();
        assert!(matches!(
            action.action,
            Some(McpAction::Legacy(Action::Key { chord })) if chord == ["cmd", "space"]
        ));
        let ready = act_params(json!({"update":{"ready":{"wait":{"duration_ms":1500}}}})).unwrap();
        assert!(matches!(
            ready.update,
            Some(Update::Ready(Action::Wait(delay))) if delay == std::time::Duration::from_millis(1500)
        ));
        assert!(
            act_params(json!({
                "action":{"hold":{"duration_ms":1000,"inputs":{"keys":{"keys":["a"]}}}}
            }))
            .is_ok(),
            "hold.duration_ms is canonical and must not be rewritten"
        );
    }

    #[test]
    fn capture_arguments_preserve_monitor_and_resolution() {
        let capture = capture_params(json!({"monitor_id":"right", "max_size":[640, 360]})).unwrap();
        assert_eq!(capture.monitor_id.as_deref(), Some("right"));
        assert_eq!(capture.max_size, Some((640, 360)));
    }

    #[test]
    fn semantic_update_accepts_the_frozen_wire_format_and_rejects_a_remote_confirmation() {
        let update = json!({"semantic_action":{
            "intent":"focus_window", "target":"Notes", "expected_effect":"Notes has focus"
        }});
        let args: Act = params(json!({"update":update})).unwrap();
        assert!(
            matches!(args.update, Some(Update::SemanticAction { target, .. }) if target == "Notes")
        );
        assert!(params::<Act>(json!({"update":update, "confirm":true})).is_err());
    }

    #[tokio::test]
    async fn mcp_call_claim_retries_until_holder_releases_then_reports_busy() {
        use std::time::Duration;
        let dir = std::env::temp_dir().join(format!(
            "deskdive-mcp-claim-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();

        // Free lock: acquired immediately, released when the call guard drops.
        let claim = acquire_call_claim(&dir, Duration::ZERO, Duration::from_millis(1))
            .await
            .expect("free lock");
        assert!(matches!(
            control::DesktopClaim::try_acquire(&dir),
            Err(control::ClaimError::Busy(_))
        ));
        drop(claim);

        // Held by another owner for the whole wait: bounded retries then Busy.
        let holder = control::DesktopClaim::try_acquire(&dir).expect("holder");
        let busy = acquire_call_claim(&dir, Duration::ZERO, Duration::from_millis(1)).await;
        assert!(matches!(busy, Err(control::ClaimError::Busy(_))));

        // Held briefly: the waiter retries and succeeds once the holder drops.
        let release = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(150));
            drop(holder);
        });
        let waited = acquire_call_claim(&dir, Duration::from_secs(5), Duration::from_millis(20))
            .await
            .expect("acquires after holder releases");
        release.join().unwrap();
        drop(waited);
        let _ = std::fs::remove_dir_all(&dir);

        for tool in [
            "desktop_observe",
            "desktop_act",
            "overlay_annotate",
            "overlay_agent_note",
            "overlay_teleprompter",
        ] {
            assert!(tool_needs_desktop_claim(tool));
        }
        for tool in ["session_status", "session_stop", "session_resume"] {
            assert!(!tool_needs_desktop_claim(tool));
        }
    }

    #[tokio::test]
    async fn mcp_overlapping_calls_share_claim_until_last_finishes() {
        use std::time::Duration;
        let dir = std::env::temp_dir().join(format!(
            "deskdive-mcp-shared-claim-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let shared: SharedCallClaim = Arc::default();
        let refs = Arc::new(());
        let serial: Arc<tokio::sync::Mutex<()>> = Arc::default();
        let zero = Duration::ZERO;
        let ms = Duration::from_millis(1);
        let hold = CallClaim::acquire(shared.clone(), refs.clone(), serial.clone(), &dir, zero, ms)
            .await
            .expect("hold acquires");
        // A priority Release during the Hold joins the same claim instead of seeing Busy.
        let release =
            CallClaim::acquire(shared.clone(), refs.clone(), serial.clone(), &dir, zero, ms)
                .await
                .expect("overlapping call shares claim");
        assert!(matches!(
            control::DesktopClaim::try_acquire(&dir),
            Err(control::ClaimError::Busy(_))
        ));
        drop(hold);
        assert!(matches!(
            control::DesktopClaim::try_acquire(&dir),
            Err(control::ClaimError::Busy(_))
        ));
        drop(release);
        let free = control::DesktopClaim::try_acquire(&dir).expect("released after last call");
        drop(free);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
