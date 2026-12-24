//! Deterministic launch-time PID-pinned approval gate (Phase A).
//!
//! Once constructed from CLI flags at process startup and installed into
//! ACTIVE_PIN, the pin set is strictly immutable for the lifetime of the
//! process. No MCP argument, config reload, or policy revision can widen or
//! clear it.

use std::fmt;
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::desktop::Rect;

/// System UI, XPC file dialogs (Phase A fail-closed), and security/auth
/// prompts that are always refused under a pin.
pub const ALWAYS_REFUSED_BUNDLES: &[&str] = &[
    // macOS system UI
    "com.apple.dock",
    "com.apple.WindowManager",
    "com.apple.controlcenter",
    "com.apple.notificationcenterui",
    "com.apple.Spotlight",
    "com.apple.systemuiserver",
    "com.apple.loginwindow",
    // Phase A: Open/Save XPC panel service (fail closed)
    "com.apple.appkit.xpc.openAndSavePanelService",
    // TCC, keychain, and authentication dialogs
    "com.apple.UserNotificationCenter",
    "com.apple.SecurityAgent",
    "com.apple.CoreServicesUIAgent",
    "com.apple.LocalAuthentication.UIAgent",
    "com.apple.AuthKitUI",
    "com.apple.authorizationhost",
    "com.apple.keychainaccess",
];

/// Immutable description of a denied system hotkey.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DeniedHotkey {
    pub label: &'static str,
    pub key: &'static str,
    pub cmd: bool,
    pub ctrl: bool,
    pub opt: bool,
    pub shift: Option<bool>,
}

/// System hotkeys refused even when a pinned application is frontmost.
pub const SYSTEM_HOTKEY_DENYLIST: &[DeniedHotkey] = &[
    // App / focus switching
    DeniedHotkey {
        label: "Cmd+Tab",
        key: "tab",
        cmd: true,
        ctrl: false,
        opt: false,
        shift: None,
    },
    DeniedHotkey {
        label: "Cmd+`",
        key: "grave",
        cmd: true,
        ctrl: false,
        opt: false,
        shift: None,
    },
    DeniedHotkey {
        label: "Cmd+H",
        key: "h",
        cmd: true,
        ctrl: false,
        opt: false,
        shift: Some(false),
    },
    DeniedHotkey {
        label: "Cmd+Option+H",
        key: "h",
        cmd: true,
        ctrl: false,
        opt: true,
        shift: None,
    },
    DeniedHotkey {
        label: "Cmd+M",
        key: "m",
        cmd: true,
        ctrl: false,
        opt: false,
        shift: Some(false),
    },
    DeniedHotkey {
        label: "Cmd+Option+M",
        key: "m",
        cmd: true,
        ctrl: false,
        opt: true,
        shift: None,
    },
    DeniedHotkey {
        label: "Cmd+Q",
        key: "q",
        cmd: true,
        ctrl: false,
        opt: false,
        shift: Some(false),
    },
    DeniedHotkey {
        label: "Cmd+Option+Esc",
        key: "escape",
        cmd: true,
        ctrl: false,
        opt: true,
        shift: None,
    },
    // Launchers / Spotlight / input source
    DeniedHotkey {
        label: "Cmd+Space",
        key: "space",
        cmd: true,
        ctrl: false,
        opt: false,
        shift: None,
    },
    DeniedHotkey {
        label: "Cmd+Option+Space",
        key: "space",
        cmd: true,
        ctrl: false,
        opt: true,
        shift: None,
    },
    DeniedHotkey {
        label: "Ctrl+Space",
        key: "space",
        cmd: false,
        ctrl: true,
        opt: false,
        shift: None,
    },
    DeniedHotkey {
        label: "Ctrl+Option+Space",
        key: "space",
        cmd: false,
        ctrl: true,
        opt: true,
        shift: None,
    },
    // Spaces / Mission Control
    DeniedHotkey {
        label: "Ctrl+Up",
        key: "up",
        cmd: false,
        ctrl: true,
        opt: false,
        shift: None,
    },
    DeniedHotkey {
        label: "Ctrl+Down",
        key: "down",
        cmd: false,
        ctrl: true,
        opt: false,
        shift: None,
    },
    DeniedHotkey {
        label: "Ctrl+Left",
        key: "left",
        cmd: false,
        ctrl: true,
        opt: false,
        shift: None,
    },
    DeniedHotkey {
        label: "Ctrl+Right",
        key: "right",
        cmd: false,
        ctrl: true,
        opt: false,
        shift: None,
    },
    DeniedHotkey {
        label: "F3",
        key: "f3",
        cmd: false,
        ctrl: false,
        opt: false,
        shift: None,
    },
    DeniedHotkey {
        label: "Cmd+F3",
        key: "f3",
        cmd: true,
        ctrl: false,
        opt: false,
        shift: None,
    },
    DeniedHotkey {
        label: "MissionControl",
        key: "missioncontrol",
        cmd: false,
        ctrl: false,
        opt: false,
        shift: None,
    },
    // Session lock / logout / power
    DeniedHotkey {
        label: "Ctrl+Cmd+Q",
        key: "q",
        cmd: true,
        ctrl: true,
        opt: false,
        shift: None,
    },
    DeniedHotkey {
        label: "Cmd+Shift+Q",
        key: "q",
        cmd: true,
        ctrl: false,
        opt: false,
        shift: Some(true),
    },
    DeniedHotkey {
        label: "Power",
        key: "power",
        cmd: false,
        ctrl: false,
        opt: false,
        shift: None,
    },
    DeniedHotkey {
        label: "Eject",
        key: "eject",
        cmd: false,
        ctrl: false,
        opt: false,
        shift: None,
    },
    // Dock / menu bar keyboard focus
    DeniedHotkey {
        label: "Ctrl+F2",
        key: "f2",
        cmd: false,
        ctrl: true,
        opt: false,
        shift: None,
    },
    DeniedHotkey {
        label: "Ctrl+F3",
        key: "f3",
        cmd: false,
        ctrl: true,
        opt: false,
        shift: None,
    },
    DeniedHotkey {
        label: "Ctrl+F8",
        key: "f8",
        cmd: false,
        ctrl: true,
        opt: false,
        shift: None,
    },
];

/// One pinned process identity captured at launch.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PinnedProc {
    pub pid: i32,
    pub start_usec: u64,
    pub bundle_id: String,
    pub app_name: String,
    pub exe_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bundle_root: Option<String>,
}

/// Immutable set of pinned process identities set once at startup.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PinSet {
    procs: Vec<PinnedProc>,
    launched_at_unix_secs: u64,
}

/// Read-only wire summary exposed via session_status, DaemonStatus, and HudSessionStatus.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PinSummary {
    pub procs: Vec<PinnedProc>,
    pub alive_count: usize,
    pub all_exited: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// Live bounds of a pinned window, included in desktop_observe metadata.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PinnedWindowBounds {
    pub pid: i32,
    pub window_id: u32,
    pub bundle_id: String,
    pub app_name: String,
    pub bounds: Rect,
}

/// Refusal reason returned by the pin gate.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PinDenial(pub String);

impl fmt::Display for PinDenial {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for PinDenial {}

/// Snapshot of a running process from the OS (or a fake table in unit tests).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProcSnapshot {
    pub pid: i32,
    pub ppid: i32,
    pub start_usec: u64,
    pub bundle_id: Option<String>,
    pub app_name: Option<String>,
    pub exe_path: Option<String>,
}

/// Topmost window owner under a pointer location or at the front of the display.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WindowOwner {
    pub pid: i32,
    pub window_id: u32,
    pub layer: i32,
    pub owner_name: Option<String>,
    pub bundle_id: Option<String>,
    pub is_deskdive_hud: bool,
}

/// OS process/focus inspection seam so all pin decisions can be unit-tested
/// purely with injected tables.
pub trait ProcessInspector {
    fn inspect(&self, pid: i32) -> Option<ProcSnapshot>;
    fn frontmost_pid(&self) -> Option<i32>;
    fn frontmost_window_owner(&self) -> Option<WindowOwner>;
}

/// Strictly immutable process-wide pin storage. Set at most once at launch;
/// no setter, clear, or widen operation exists.
static ACTIVE_PIN: OnceLock<PinSet> = OnceLock::new();

/// Install the launch-time pin set. Fails if already installed.
pub fn install(pin: PinSet) -> Result<(), String> {
    ACTIVE_PIN
        .set(pin)
        .map_err(|_| "pin: process pin set is already installed and immutable".to_owned())
}

/// Read the active immutable pin set, if this process was launched pinned.
pub fn active() -> Option<&'static PinSet> {
    ACTIVE_PIN.get()
}

/// Whether this process is running under an active PID pin.
pub fn is_pinned() -> bool {
    ACTIVE_PIN.get().is_some()
}

/// Extract the top-level .app/ bundle root prefix from an executable path.
pub fn bundle_root_from_exe(exe_path: &str) -> Option<String> {
    let idx = exe_path.find(".app/Contents/")?;
    Some(format!("{}.app/", &exe_path[..idx]))
}

fn is_inner_helper_exe(exe_path: &str) -> bool {
    exe_path.contains(".app/Contents/Frameworks/")
        || exe_path.contains(".app/Contents/Helpers/")
        || exe_path.contains(".app/Contents/XPCServices/")
}

fn is_always_refused_bundle(bundle_id: Option<&str>) -> bool {
    let Some(bundle) = bundle_id else {
        return false;
    };
    ALWAYS_REFUSED_BUNDLES
        .iter()
        .any(|denied| denied.eq_ignore_ascii_case(bundle))
}

fn format_owner_label(pid: i32, name: Option<&str>, bundle_id: Option<&str>) -> String {
    let display_name = name
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("unknown");
    match bundle_id.map(str::trim).filter(|s| !s.is_empty()) {
        Some(bundle) => format!("pid {pid} {display_name} ({bundle})"),
        None => format!("pid {pid} {display_name}"),
    }
}

fn normalize_key(key: &str) -> String {
    let k = key.trim().to_ascii_lowercase();
    match k.as_str() {
        "`" | "backquote" | "grave" | "tilde" => "grave".into(),
        "esc" | "escape" => "escape".into(),
        " " | "space" | "spacebar" => "space".into(),
        "arrowup" | "up" => "up".into(),
        "arrowdown" | "down" => "down".into(),
        "arrowleft" | "left" => "left".into(),
        "arrowright" | "right" => "right".into(),
        "mission_control" | "missioncontrol" => "missioncontrol".into(),
        other => other.to_owned(),
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct ModFlags {
    cmd: bool,
    ctrl: bool,
    opt: bool,
    shift: bool,
}

fn parse_modifiers(held: &[String]) -> ModFlags {
    let mut flags = ModFlags::default();
    for raw in held {
        match raw.trim().to_ascii_lowercase().as_str() {
            "cmd" | "command" | "meta" | "super" | "lmeta" | "rmeta" | "lcmd" | "rcmd" => {
                flags.cmd = true;
            }
            "ctrl" | "control" | "lcontrol" | "rcontrol" | "lctrl" | "rctrl" => {
                flags.ctrl = true;
            }
            "alt" | "option" | "opt" | "lalt" | "ralt" | "loption" | "roption" => {
                flags.opt = true;
            }
            "shift" | "lshift" | "rshift" => {
                flags.shift = true;
            }
            _ => {}
        }
    }
    flags
}

/// Check whether pressing key while held_modifiers are down matches the
/// system hotkey denylist.
pub fn is_denied_hotkey(key: &str, held_modifiers: &[String]) -> Option<&'static str> {
    let norm = normalize_key(key);
    let mods = parse_modifiers(held_modifiers);
    for entry in SYSTEM_HOTKEY_DENYLIST {
        if entry.key == norm
            && entry.cmd == mods.cmd
            && entry.ctrl == mods.ctrl
            && entry.opt == mods.opt
            && entry.shift.is_none_or(|req| req == mods.shift)
        {
            return Some(entry.label);
        }
    }
    None
}

impl PinSet {
    pub fn new(procs: Vec<PinnedProc>) -> Result<Self, String> {
        if procs.is_empty() {
            return Err("pin: at least one running process must be pinned".to_owned());
        }
        let launched_at_unix_secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        Ok(Self {
            procs,
            launched_at_unix_secs,
        })
    }

    pub fn procs(&self) -> &[PinnedProc] {
        &self.procs
    }

    pub fn launched_at_unix_secs(&self) -> u64 {
        self.launched_at_unix_secs
    }

    pub fn startup_banner(&self) -> String {
        let items: Vec<String> = self
            .procs
            .iter()
            .map(|p| {
                if p.bundle_id.is_empty() {
                    format!("{} {}", p.pid, p.app_name)
                } else {
                    format!("{} {} ({})", p.pid, p.app_name, p.bundle_id)
                }
            })
            .collect();
        format!("PINNED: {}", items.join("; "))
    }

    pub fn summary_with(&self, inspector: &dyn ProcessInspector) -> PinSummary {
        let alive_count = self
            .procs
            .iter()
            .filter(|p| {
                inspector
                    .inspect(p.pid)
                    .is_some_and(|snap| snap.start_usec == p.start_usec)
            })
            .count();
        let all_exited = alive_count == 0;
        let note = all_exited.then(|| "pin: all pinned processes exited".to_owned());
        PinSummary {
            procs: self.procs.clone(),
            alive_count,
            all_exited,
            note,
        }
    }

    pub fn is_pid_allowed(&self, pid: i32, inspector: &dyn ProcessInspector) -> Result<(), String> {
        if pid <= 0 {
            return Err(format!("invalid pid {pid}"));
        }
        let Some(proc_snap) = inspector.inspect(pid) else {
            return Err(format!(
                "pid {pid} is not running or could not be inspected"
            ));
        };
        if is_always_refused_bundle(proc_snap.bundle_id.as_deref()) {
            return Err(format!(
                "{} is a protected system/dialog process",
                format_owner_label(
                    proc_snap.pid,
                    proc_snap.app_name.as_deref(),
                    proc_snap.bundle_id.as_deref(),
                )
            ));
        }

        if let Some(pinned) = self.procs.iter().find(|p| p.pid == proc_snap.pid) {
            if pinned.start_usec == proc_snap.start_usec {
                return Ok(());
            }
            return Err(format!(
                "{} has different start time than pinned pid {} (PID reused)",
                format_owner_label(
                    proc_snap.pid,
                    proc_snap.app_name.as_deref(),
                    proc_snap.bundle_id.as_deref(),
                ),
                pinned.pid
            ));
        }

        let mut cur_ppid = proc_snap.ppid;
        for _ in 0..8 {
            if cur_ppid <= 1 {
                break;
            }
            let Some(anc) = inspector.inspect(cur_ppid) else {
                break;
            };
            if let Some(pinned) = self.procs.iter().find(|p| p.pid == anc.pid) {
                if pinned.start_usec != anc.start_usec {
                    break;
                }
                if proc_snap.start_usec < pinned.start_usec {
                    break;
                }
                if let (Some(root), Some(exe)) =
                    (pinned.bundle_root.as_deref(), proc_snap.exe_path.as_deref())
                    && exe.starts_with(root)
                {
                    return Ok(());
                }
                return Err(format!(
                    "{} is a child outside pinned bundle {}",
                    format_owner_label(
                        proc_snap.pid,
                        proc_snap.app_name.as_deref(),
                        proc_snap.bundle_id.as_deref(),
                    ),
                    pinned.bundle_id
                ));
            }
            if anc.ppid == cur_ppid {
                break;
            }
            cur_ppid = anc.ppid;
        }

        Err(format!(
            "{}, not pinned",
            format_owner_label(
                proc_snap.pid,
                proc_snap.app_name.as_deref(),
                proc_snap.bundle_id.as_deref(),
            )
        ))
    }

    pub fn check_pointer_target(
        &self,
        action: &str,
        x: f64,
        y: f64,
        owner: Option<&WindowOwner>,
        inspector: &dyn ProcessInspector,
    ) -> Result<(), PinDenial> {
        let Some(owner) = owner else {
            return Err(PinDenial(format!(
                "pin: refused {action} at ({x:.0},{y:.0}); no window under pointer"
            )));
        };
        if owner.is_deskdive_hud {
            return Err(PinDenial(format!(
                "pin: refused {action} at ({x:.0},{y:.0}); DeskDive HUD window is not pinned"
            )));
        }
        if is_always_refused_bundle(owner.bundle_id.as_deref()) {
            return Err(PinDenial(format!(
                "pin: refused {action} at ({x:.0},{y:.0}); window owned by {}, blocked system/dialog surface",
                format_owner_label(
                    owner.pid,
                    owner.owner_name.as_deref(),
                    owner.bundle_id.as_deref(),
                )
            )));
        }
        match self.is_pid_allowed(owner.pid, inspector) {
            Ok(()) => Ok(()),
            Err(reason) => Err(PinDenial(format!(
                "pin: refused {action} at ({x:.0},{y:.0}); window owned by {reason}"
            ))),
        }
    }

    pub fn check_keyboard(
        &self,
        action: &str,
        key: Option<&str>,
        held_modifiers: &[String],
        inspector: &dyn ProcessInspector,
    ) -> Result<(), PinDenial> {
        let Some(front_pid) = inspector.frontmost_pid() else {
            return Err(PinDenial(format!(
                "pin: refused {action}; frontmost application could not be determined"
            )));
        };
        if let Err(reason) = self.is_pid_allowed(front_pid, inspector) {
            return Err(PinDenial(format!(
                "pin: refused {action}; frontmost app {reason}"
            )));
        }
        if let Some(win) = inspector.frontmost_window_owner() {
            if win.is_deskdive_hud {
                return Err(PinDenial(format!(
                    "pin: refused {action}; DeskDive HUD window is frontmost"
                )));
            }
            if is_always_refused_bundle(win.bundle_id.as_deref()) {
                return Err(PinDenial(format!(
                    "pin: refused {action}; frontmost window owned by {}, blocked system/dialog surface",
                    format_owner_label(
                        win.pid,
                        win.owner_name.as_deref(),
                        win.bundle_id.as_deref(),
                    )
                )));
            }
            if let Err(reason) = self.is_pid_allowed(win.pid, inspector) {
                return Err(PinDenial(format!(
                    "pin: refused {action}; frontmost window owned by {reason}"
                )));
            }
        }
        if let Some(k) = key
            && let Some(denied) = is_denied_hotkey(k, held_modifiers)
        {
            return Err(PinDenial(format!(
                "pin: refused {action}; system hotkey {denied} is blocked while pinned"
            )));
        }
        Ok(())
    }

    pub fn check_native(
        &self,
        intent: &str,
        target: &str,
        inspector: &dyn ProcessInspector,
    ) -> Result<(), PinDenial> {
        match intent {
            "launch_app" => Err(PinDenial(format!(
                "pin: refused launch_app ({target}); launching apps is blocked while pinned"
            ))),
            "open_url" => Err(PinDenial(format!(
                "pin: refused open_url ({target}); opening URLs is blocked while pinned"
            ))),
            "focus_window" => {
                let needle = target.trim();
                let needle_root = normalize_app_path(needle);
                let matched = self.procs.iter().find(|p| {
                    let matches_name = !needle.is_empty()
                        && (p.bundle_id.eq_ignore_ascii_case(needle)
                            || p.app_name.eq_ignore_ascii_case(needle)
                            || p.bundle_root
                                .as_deref()
                                .zip(needle_root.as_deref())
                                .is_some_and(|(r, n)| r.eq_ignore_ascii_case(n)));
                    matches_name && self.is_pid_allowed(p.pid, inspector).is_ok()
                });
                if matched.is_some() {
                    Ok(())
                } else {
                    Err(PinDenial(format!(
                        "pin: refused focus_window ({target}); target does not match any live pinned app"
                    )))
                }
            }
            other => Err(PinDenial(format!(
                "pin: refused native action {other} ({target}) while pinned"
            ))),
        }
    }
}

impl PinSummary {
    pub fn matches_pinned(&self, other: &PinSummary) -> bool {
        let mut a: Vec<(i32, u64, &str)> = self
            .procs
            .iter()
            .map(|p| (p.pid, p.start_usec, p.bundle_id.as_str()))
            .collect();
        let mut b: Vec<(i32, u64, &str)> = other
            .procs
            .iter()
            .map(|p| (p.pid, p.start_usec, p.bundle_id.as_str()))
            .collect();
        a.sort_unstable();
        b.sort_unstable();
        a == b
    }
}

pub fn check_pin_compatibility(
    local: Option<&PinSummary>,
    remote: Option<&PinSummary>,
) -> Result<(), String> {
    match (local, remote) {
        (Some(_), None) => {
            Err("pin: refusing to attach pinned client to an unpinned resident session".to_owned())
        }
        (Some(l), Some(r)) => {
            if l.matches_pinned(r) {
                Ok(())
            } else {
                Err(
                    "pin: refusing to attach; resident session pin does not match client pin"
                        .to_owned(),
                )
            }
        }
        (None, Some(_)) | (None, None) => Ok(()),
    }
}

fn normalize_app_path(spec: &str) -> Option<String> {
    let trimmed = spec.trim().trim_end_matches('/');
    if trimmed.ends_with(".app") {
        Some(format!("{trimmed}/"))
    } else {
        None
    }
}

fn snapshot_to_pinned(snap: &ProcSnapshot) -> PinnedProc {
    let exe_path = snap.exe_path.clone().unwrap_or_default();
    let bundle_root = bundle_root_from_exe(&exe_path);
    let app_name = snap
        .app_name
        .clone()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            std::path::Path::new(&exe_path)
                .file_name()
                .and_then(|s| s.to_str())
                .map(str::to_owned)
        })
        .unwrap_or_else(|| format!("pid-{}", snap.pid));
    PinnedProc {
        pid: snap.pid,
        start_usec: snap.start_usec,
        bundle_id: snap.bundle_id.clone().unwrap_or_default(),
        app_name,
        exe_path,
        bundle_root,
    }
}

pub fn resolve_from_snapshots(
    allow_pids: &[i32],
    allow_apps: &[String],
    snapshots: &[ProcSnapshot],
    self_pid: i32,
) -> Result<Option<PinSet>, String> {
    if allow_pids.is_empty() && allow_apps.is_empty() {
        return Ok(None);
    }

    let mut resolved: Vec<PinnedProc> = Vec::new();
    let mut push_unique = |proc_item: PinnedProc| {
        if !resolved
            .iter()
            .any(|p| p.pid == proc_item.pid && p.start_usec == proc_item.start_usec)
        {
            resolved.push(proc_item);
        }
    };

    for &pid in allow_pids {
        if pid <= 0 {
            return Err(format!("pin: --allow-pid {pid} is not a valid process ID"));
        }
        if pid == self_pid {
            return Err(format!(
                "pin: --allow-pid {pid} cannot pin DeskDive's own process"
            ));
        }
        let Some(snap) = snapshots.iter().find(|s| s.pid == pid) else {
            return Err(format!(
                "pin: --allow-pid {pid}: process is not currently running"
            ));
        };
        if is_always_refused_bundle(snap.bundle_id.as_deref()) {
            return Err(format!(
                "pin: --allow-pid {pid}: refusing to pin protected system/dialog process"
            ));
        }
        push_unique(snapshot_to_pinned(snap));
    }

    for raw in allow_apps {
        let spec = raw.trim();
        if spec.is_empty() {
            return Err("pin: --allow-apps contains an empty app entry".to_owned());
        }
        let spec_root = normalize_app_path(spec);
        let matches: Vec<&ProcSnapshot> = snapshots
            .iter()
            .filter(|s| {
                if s.pid <= 0 || s.pid == self_pid {
                    return false;
                }
                if is_always_refused_bundle(s.bundle_id.as_deref()) {
                    return false;
                }
                if s.exe_path.as_deref().is_some_and(is_inner_helper_exe) {
                    return false;
                }
                let by_bundle = s
                    .bundle_id
                    .as_deref()
                    .is_some_and(|b| b.eq_ignore_ascii_case(spec));
                let by_name = s
                    .app_name
                    .as_deref()
                    .is_some_and(|n| n.eq_ignore_ascii_case(spec));
                let by_path = spec_root.as_deref().is_some_and(|root| {
                    s.exe_path
                        .as_deref()
                        .and_then(bundle_root_from_exe)
                        .is_some_and(|exe_root| exe_root.eq_ignore_ascii_case(root))
                });
                by_bundle || by_name || by_path
            })
            .collect();

        if matches.is_empty() {
            return Err(format!(
                "pin: --allow-apps '{spec}': no matching running application found"
            ));
        }
        for snap in matches {
            push_unique(snapshot_to_pinned(snap));
        }
    }

    PinSet::new(resolved).map(Some)
}

#[cfg(target_os = "macos")]
mod macos_live {
    use super::*;
    use std::ffi::CStr;

    pub(super) fn inspect_pid(pid: i32) -> Option<ProcSnapshot> {
        if pid <= 0 {
            return None;
        }
        let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
        let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
        let ret = unsafe {
            libc::proc_pidinfo(
                pid,
                libc::PROC_PIDTBSDINFO,
                0,
                (&mut info as *mut libc::proc_bsdinfo).cast(),
                size,
            )
        };
        if ret < size {
            return None;
        }
        let start_usec = info
            .pbi_start_tvsec
            .saturating_mul(1_000_000)
            .saturating_add(info.pbi_start_tvusec);
        let exe_path = pid_exe_path(pid);
        let bundle_id = crate::desktop::macos::screen::bundle_id_for_pid(pid);
        let app_name = crate::desktop::macos::screen::localized_name_for_pid(pid).or_else(|| {
            let raw_name = unsafe { CStr::from_ptr(info.pbi_name.as_ptr().cast()) }
                .to_string_lossy()
                .trim()
                .to_owned();
            if !raw_name.is_empty() {
                Some(raw_name)
            } else {
                let comm = unsafe { CStr::from_ptr(info.pbi_comm.as_ptr().cast()) }
                    .to_string_lossy()
                    .trim()
                    .to_owned();
                (!comm.is_empty()).then_some(comm)
            }
        });
        Some(ProcSnapshot {
            pid,
            ppid: info.pbi_ppid as i32,
            start_usec,
            bundle_id,
            app_name,
            exe_path,
        })
    }

    fn pid_exe_path(pid: i32) -> Option<String> {
        let mut buf = vec![0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
        let ret = unsafe { libc::proc_pidpath(pid, buf.as_mut_ptr().cast(), buf.len() as u32) };
        if ret <= 0 {
            return None;
        }
        let bytes = &buf[..ret as usize];
        std::str::from_utf8(bytes)
            .ok()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    }

    // <libproc.h>: #define PROC_ALL_PIDS 1
    const PROC_ALL_PIDS: u32 = 1;

    pub(super) fn list_all_snapshots() -> Vec<ProcSnapshot> {
        let count = unsafe { libc::proc_listpids(PROC_ALL_PIDS, 0, std::ptr::null_mut(), 0) };
        if count <= 0 {
            return Vec::new();
        }
        let cap = (count as usize / std::mem::size_of::<libc::pid_t>()) + 64;
        let mut pids = vec![0 as libc::pid_t; cap];
        let bytes = unsafe {
            libc::proc_listpids(
                PROC_ALL_PIDS,
                0,
                pids.as_mut_ptr().cast(),
                (pids.len() * std::mem::size_of::<libc::pid_t>()) as libc::c_int,
            )
        };
        if bytes <= 0 {
            return Vec::new();
        }
        let n = bytes as usize / std::mem::size_of::<libc::pid_t>();
        pids.truncate(n);
        pids.into_iter()
            .filter(|&pid| pid > 0)
            .filter_map(inspect_pid)
            .collect()
    }

    pub(super) struct LiveInspector;

    impl ProcessInspector for LiveInspector {
        fn inspect(&self, pid: i32) -> Option<ProcSnapshot> {
            inspect_pid(pid)
        }

        fn frontmost_pid(&self) -> Option<i32> {
            crate::desktop::macos::screen::frontmost_app_pid()
        }

        fn frontmost_window_owner(&self) -> Option<WindowOwner> {
            crate::desktop::macos::screen::frontmost_window_owner_live()
        }
    }
}

#[cfg(not(target_os = "macos"))]
mod fallback_live {
    use super::*;

    pub(super) struct LiveInspector;

    impl ProcessInspector for LiveInspector {
        fn inspect(&self, _pid: i32) -> Option<ProcSnapshot> {
            None
        }
        fn frontmost_pid(&self) -> Option<i32> {
            None
        }
        fn frontmost_window_owner(&self) -> Option<WindowOwner> {
            None
        }
    }
}

pub fn resolve_and_install_at_launch(
    allow_pids: &[i32],
    allow_apps: &[String],
) -> Result<Option<&'static PinSet>, String> {
    if allow_pids.is_empty() && allow_apps.is_empty() {
        return Ok(None);
    }
    #[cfg(target_os = "macos")]
    let snapshots = macos_live::list_all_snapshots();
    #[cfg(not(target_os = "macos"))]
    let snapshots: Vec<ProcSnapshot> = Vec::new();

    let Some(pin) = resolve_from_snapshots(
        allow_pids,
        allow_apps,
        &snapshots,
        std::process::id() as i32,
    )?
    else {
        return Ok(None);
    };
    eprintln!("{}", pin.startup_banner());
    install(pin)?;
    Ok(active())
}

pub fn active_summary() -> Option<PinSummary> {
    let pin = active()?;
    #[cfg(target_os = "macos")]
    {
        Some(pin.summary_with(&macos_live::LiveInspector))
    }
    #[cfg(not(target_os = "macos"))]
    {
        Some(pin.summary_with(&fallback_live::LiveInspector))
    }
}

pub fn check_live_pointer(
    action: &str,
    x: f64,
    y: f64,
    owner: Option<&WindowOwner>,
) -> Result<(), PinDenial> {
    let Some(pin) = active() else {
        return Ok(());
    };
    #[cfg(target_os = "macos")]
    {
        pin.check_pointer_target(action, x, y, owner, &macos_live::LiveInspector)
    }
    #[cfg(not(target_os = "macos"))]
    {
        pin.check_pointer_target(action, x, y, owner, &fallback_live::LiveInspector)
    }
}

pub fn check_live_keyboard(
    action: &str,
    key: Option<&str>,
    held_modifiers: &[String],
) -> Result<(), PinDenial> {
    let Some(pin) = active() else {
        return Ok(());
    };
    #[cfg(target_os = "macos")]
    {
        pin.check_keyboard(action, key, held_modifiers, &macos_live::LiveInspector)
    }
    #[cfg(not(target_os = "macos"))]
    {
        pin.check_keyboard(action, key, held_modifiers, &fallback_live::LiveInspector)
    }
}

pub fn check_live_native(intent: &str, target: &str) -> Result<(), PinDenial> {
    let Some(pin) = active() else {
        return Ok(());
    };
    #[cfg(target_os = "macos")]
    {
        pin.check_native(intent, target, &macos_live::LiveInspector)
    }
    #[cfg(not(target_os = "macos"))]
    {
        pin.check_native(intent, target, &fallback_live::LiveInspector)
    }
}

pub fn check_live_pid(pid: i32) -> Result<(), PinDenial> {
    let Some(pin) = active() else {
        return Ok(());
    };
    #[cfg(target_os = "macos")]
    let res = pin.is_pid_allowed(pid, &macos_live::LiveInspector);
    #[cfg(not(target_os = "macos"))]
    let res = pin.is_pid_allowed(pid, &fallback_live::LiveInspector);
    res.map_err(|reason| PinDenial(format!("pin: refused target; {reason}")))
}

pub fn check_dry_run_update(
    update: &crate::control::Update,
    active_window_pid: Option<u32>,
) -> Result<(), PinDenial> {
    let Some(pin) = active() else {
        return Ok(());
    };
    #[cfg(target_os = "macos")]
    let inspector = &macos_live::LiveInspector;
    #[cfg(not(target_os = "macos"))]
    let inspector = &fallback_live::LiveInspector;
    check_dry_run_update_with(pin, update, active_window_pid, inspector)
}

pub fn check_dry_run_update_with(
    pin: &PinSet,
    update: &crate::control::Update,
    active_window_pid: Option<u32>,
    inspector: &dyn ProcessInspector,
) -> Result<(), PinDenial> {
    use crate::control::{Action, Update};
    match update {
        Update::SemanticAction { intent, target, .. } => {
            pin.check_native(intent, target, inspector)
        }
        Update::Ready(action) => match action {
            Action::Key { chord } => {
                if let Some((last, mods)) = chord.split_last() {
                    pin.check_keyboard("key", Some(last), mods, inspector)?;
                }
                Ok(())
            }
            Action::Text(_) => pin.check_keyboard("text", None, &[], inspector),
            Action::Click { .. } | Action::Drag { .. } | Action::Scroll { .. } => {
                let target_pid = active_window_pid
                    .map(|p| p as i32)
                    .or_else(|| inspector.frontmost_pid());
                if let Some(pid) = target_pid {
                    pin.is_pid_allowed(pid, inspector).map_err(|reason| {
                        PinDenial(format!("pin: dry-run refused pointer action; {reason}"))
                    })?;
                }
                Ok(())
            }
            _ => Ok(()),
        },
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    struct FakeInspector {
        procs: HashMap<i32, ProcSnapshot>,
        front_pid: Option<i32>,
        front_window: Option<WindowOwner>,
    }

    impl FakeInspector {
        fn new(procs: Vec<ProcSnapshot>, front_pid: Option<i32>) -> Self {
            Self {
                procs: procs.into_iter().map(|p| (p.pid, p)).collect(),
                front_pid,
                front_window: None,
            }
        }

        fn with_front_window(mut self, win: WindowOwner) -> Self {
            self.front_window = Some(win);
            self
        }
    }

    impl ProcessInspector for FakeInspector {
        fn inspect(&self, pid: i32) -> Option<ProcSnapshot> {
            self.procs.get(&pid).cloned()
        }
        fn frontmost_pid(&self) -> Option<i32> {
            self.front_pid
        }
        fn frontmost_window_owner(&self) -> Option<WindowOwner> {
            self.front_window.clone()
        }
    }

    fn claude_snap() -> ProcSnapshot {
        ProcSnapshot {
            pid: 47498,
            ppid: 1,
            start_usec: 1_700_000_000_000_000,
            bundle_id: Some("com.anthropic.claudefordesktop".into()),
            app_name: Some("Claude".into()),
            exe_path: Some("/Applications/Claude.app/Contents/MacOS/Claude".into()),
        }
    }

    fn claude_helper_snap() -> ProcSnapshot {
        ProcSnapshot {
            pid: 47510,
            ppid: 47498,
            start_usec: 1_700_000_001_000_000,
            bundle_id: Some("com.anthropic.claudefordesktop.helper".into()),
            app_name: Some("Claude Helper (Renderer)".into()),
            exe_path: Some(
                "/Applications/Claude.app/Contents/Frameworks/Claude Helper (Renderer).app/Contents/MacOS/Claude Helper (Renderer)"
                    .into(),
            ),
        }
    }

    fn codex_snap() -> ProcSnapshot {
        ProcSnapshot {
            pid: 33328,
            ppid: 1,
            start_usec: 1_700_000_000_500_000,
            bundle_id: Some("com.openai.codex".into()),
            app_name: Some("ChatGPT".into()),
            exe_path: Some("/Applications/ChatGPT.app/Contents/MacOS/ChatGPT".into()),
        }
    }

    fn finder_snap() -> ProcSnapshot {
        ProcSnapshot {
            pid: 901,
            ppid: 1,
            start_usec: 1_699_000_000_000_000,
            bundle_id: Some("com.apple.finder".into()),
            app_name: Some("Finder".into()),
            exe_path: Some("/System/Library/CoreServices/Finder.app/Contents/MacOS/Finder".into()),
        }
    }

    fn dock_snap() -> ProcSnapshot {
        ProcSnapshot {
            pid: 500,
            ppid: 1,
            start_usec: 1_699_000_000_000_000,
            bundle_id: Some("com.apple.dock".into()),
            app_name: Some("Dock".into()),
            exe_path: Some("/System/Library/CoreServices/Dock.app/Contents/MacOS/Dock".into()),
        }
    }

    fn open_save_panel_snap() -> ProcSnapshot {
        ProcSnapshot {
            pid: 8800,
            ppid: 1,
            start_usec: 1_700_000_010_000_000,
            bundle_id: Some("com.apple.appkit.xpc.openAndSavePanelService".into()),
            app_name: Some("com.apple.appkit.xpc.openAndSavePanelService".into()),
            exe_path: Some(
                "/System/Library/Frameworks/AppKit.framework/Versions/C/XPCServices/com.apple.appkit.xpc.openAndSavePanelService.xpc/Contents/MacOS/com.apple.appkit.xpc.openAndSavePanelService"
                    .into(),
            ),
        }
    }

    fn tcc_dialog_snap() -> ProcSnapshot {
        ProcSnapshot {
            pid: 8900,
            ppid: 1,
            start_usec: 1_700_000_020_000_000,
            bundle_id: Some("com.apple.UserNotificationCenter".into()),
            app_name: Some("UserNotificationCenter".into()),
            exe_path: Some("/System/Library/CoreServices/UserNotificationCenter.app/Contents/MacOS/UserNotificationCenter".into()),
        }
    }

    fn security_agent_snap() -> ProcSnapshot {
        ProcSnapshot {
            pid: 8901,
            ppid: 1,
            start_usec: 1_700_000_020_000_000,
            bundle_id: Some("com.apple.SecurityAgent".into()),
            app_name: Some("SecurityAgent".into()),
            exe_path: Some("/System/Library/Frameworks/Security.framework/Versions/A/MachServices/SecurityAgent.bundle/Contents/MacOS/SecurityAgent".into()),
        }
    }

    fn spawned_shell_snap() -> ProcSnapshot {
        ProcSnapshot {
            pid: 47999,
            ppid: 47498,
            start_usec: 1_700_000_005_000_000,
            bundle_id: Some("com.apple.Terminal".into()),
            app_name: Some("zsh".into()),
            exe_path: Some("/bin/zsh".into()),
        }
    }

    fn pin_claude_and_codex() -> PinSet {
        resolve_from_snapshots(
            &[],
            &[
                "com.anthropic.claudefordesktop".into(),
                "com.openai.codex".into(),
            ],
            &[
                claude_snap(),
                claude_helper_snap(),
                codex_snap(),
                finder_snap(),
            ],
            99999,
        )
        .unwrap()
        .unwrap()
    }

    fn owner_for(snap: &ProcSnapshot, layer: i32) -> WindowOwner {
        WindowOwner {
            pid: snap.pid,
            window_id: (snap.pid as u32) * 10,
            layer,
            owner_name: snap.app_name.clone(),
            bundle_id: snap.bundle_id.clone(),
            is_deskdive_hud: false,
        }
    }

    #[test]
    fn cases_1_to_5_click_targets() {
        let pin = pin_claude_and_codex();
        let inspector =
            FakeInspector::new(vec![claude_snap(), finder_snap(), dock_snap()], Some(47498));

        assert!(
            pin.check_pointer_target(
                "click",
                400.0,
                300.0,
                Some(&owner_for(&claude_snap(), 0)),
                &inspector
            )
            .is_ok()
        );

        let err = pin
            .check_pointer_target(
                "click",
                812.0,
                344.0,
                Some(&owner_for(&finder_snap(), 0)),
                &inspector,
            )
            .unwrap_err();
        assert!(err.0.contains("pin: refused click"));
        assert!(err.0.contains("901"));
        assert!(err.0.contains("Finder"));
        assert!(err.0.contains("com.apple.finder"));

        assert!(
            pin.check_pointer_target(
                "click",
                400.0,
                300.0,
                Some(&owner_for(&finder_snap(), 0)),
                &inspector
            )
            .is_err()
        );

        for (bundle, name, layer) in [
            ("com.apple.dock", "Dock", 20),
            ("com.apple.systemuiserver", "SystemUIServer", 25),
            ("com.apple.Spotlight", "Spotlight", 23),
            ("com.apple.notificationcenterui", "NotificationCenter", 25),
        ] {
            let sys_owner = WindowOwner {
                pid: 500,
                window_id: 5000,
                layer,
                owner_name: Some(name.into()),
                bundle_id: Some(bundle.into()),
                is_deskdive_hud: false,
            };
            let err = pin
                .check_pointer_target("click", 50.0, 10.0, Some(&sys_owner), &inspector)
                .unwrap_err();
            assert!(
                err.0.contains("pin: refused click"),
                "expected refusal for {bundle}"
            );
        }

        let hud_owner = WindowOwner {
            pid: 99999,
            window_id: 7001,
            layer: 25,
            owner_name: Some("deskdive".into()),
            bundle_id: None,
            is_deskdive_hud: true,
        };
        let err = pin
            .check_pointer_target("click", 1200.0, 20.0, Some(&hud_owner), &inspector)
            .unwrap_err();
        assert!(err.0.contains("DeskDive HUD"));
    }

    #[test]
    fn case_6_scroll_pinned_vs_non_pinned() {
        let pin = pin_claude_and_codex();
        let inspector = FakeInspector::new(vec![claude_snap(), finder_snap()], Some(47498));
        assert!(
            pin.check_pointer_target(
                "scroll",
                200.0,
                200.0,
                Some(&owner_for(&claude_snap(), 0)),
                &inspector
            )
            .is_ok()
        );
        assert!(
            pin.check_pointer_target(
                "scroll",
                200.0,
                200.0,
                Some(&owner_for(&finder_snap(), 0)),
                &inspector
            )
            .is_err()
        );
    }

    #[test]
    fn cases_7_to_9_drag_path_checks() {
        let pin = pin_claude_and_codex();
        let inspector = FakeInspector::new(
            vec![claude_snap(), codex_snap(), finder_snap()],
            Some(47498),
        );
        let claude_w = owner_for(&claude_snap(), 0);
        let codex_w = owner_for(&codex_snap(), 0);
        let finder_w = owner_for(&finder_snap(), 0);

        for (x, owner) in [(100.0, &claude_w), (200.0, &claude_w), (300.0, &codex_w)] {
            assert!(
                pin.check_pointer_target("drag", x, 200.0, Some(owner), &inspector)
                    .is_ok()
            );
        }
        assert!(
            pin.check_pointer_target("drag", 100.0, 200.0, Some(&claude_w), &inspector)
                .is_ok()
        );
        assert!(
            pin.check_pointer_target("drag", 500.0, 200.0, Some(&finder_w), &inspector)
                .is_err()
        );

        let path = [(100.0, &claude_w), (250.0, &finder_w), (400.0, &codex_w)];
        let results: Vec<bool> = path
            .iter()
            .map(|(x, o)| {
                pin.check_pointer_target("drag", *x, 200.0, Some(o), &inspector)
                    .is_ok()
            })
            .collect();
        assert_eq!(results, vec![true, false, true]);
    }

    #[test]
    fn cases_10_to_12_keyboard_and_mid_text_focus_change() {
        let pin = pin_claude_and_codex();
        let pinned_front = FakeInspector::new(vec![claude_snap(), finder_snap()], Some(47498));
        let non_pinned_front = FakeInspector::new(vec![claude_snap(), finder_snap()], Some(901));

        assert!(pin.check_keyboard("text", None, &[], &pinned_front).is_ok());
        assert!(
            pin.check_keyboard("key", Some("a"), &[], &pinned_front)
                .is_ok()
        );

        let err = pin
            .check_keyboard("text", None, &[], &non_pinned_front)
            .unwrap_err();
        assert!(err.0.contains("Finder"));

        let mut posted = String::new();
        let mut refused_at = None;
        for (idx, ch) in "hello".chars().enumerate() {
            let insp = if idx < 2 {
                &pinned_front
            } else {
                &non_pinned_front
            };
            match pin.check_keyboard("text", None, &[], insp) {
                Ok(()) => posted.push(ch),
                Err(_) => {
                    refused_at = Some(idx);
                    break;
                }
            }
        }
        assert_eq!(posted, "he");
        assert_eq!(refused_at, Some(2));
    }

    #[test]
    fn cases_13_to_14_hotkeys() {
        let pin = pin_claude_and_codex();
        let insp = FakeInspector::new(vec![claude_snap()], Some(47498));

        let denied_cases: &[(&str, &[&str])] = &[
            ("Tab", &["Cmd"]),
            ("Tab", &["Cmd", "Shift"]),
            ("Space", &["Cmd"]),
            ("q", &["Cmd"]),
            ("h", &["Cmd"]),
            ("m", &["Cmd"]),
            ("Escape", &["Cmd", "Option"]),
            ("Up", &["Ctrl"]),
            ("q", &["Ctrl", "Cmd"]),
            ("q", &["Cmd", "Shift"]),
            ("`", &["Cmd"]),
            ("F3", &[]),
            ("F2", &["Ctrl"]),
        ];
        for (key, mods) in denied_cases {
            let held: Vec<String> = mods.iter().map(|s| (*s).to_owned()).collect();
            let err = pin
                .check_keyboard("key", Some(key), &held, &insp)
                .expect_err(&format!("expected hotkey {mods:?}+{key} to be denied"));
            assert!(err.0.contains("system hotkey"));
        }

        for (key, mods) in [
            ("c", &["Cmd"][..]),
            ("v", &["Cmd"][..]),
            ("s", &["Cmd"][..]),
            ("k", &["Cmd"][..]),
            ("a", &["Meta"][..]),
            ("z", &["Cmd", "Shift"][..]),
        ] {
            let held: Vec<String> = mods.iter().map(|s| (*s).to_owned()).collect();
            assert!(
                pin.check_keyboard("key", Some(key), &held, &insp).is_ok(),
                "expected {mods:?}+{key} to be allowed"
            );
        }
    }

    #[test]
    fn cases_17_to_18_native_actions() {
        let pin = pin_claude_and_codex();
        let insp = FakeInspector::new(vec![claude_snap(), finder_snap()], Some(47498));

        assert!(pin.check_native("focus_window", "Claude", &insp).is_ok());
        assert!(
            pin.check_native("focus_window", "com.anthropic.claudefordesktop", &insp)
                .is_ok()
        );
        assert!(
            pin.check_native("focus_window", "/Applications/Claude.app", &insp)
                .is_ok()
        );
        assert!(pin.check_native("focus_window", "Finder", &insp).is_err());
        assert!(pin.check_native("focus_window", "Safari", &insp).is_err());

        assert!(pin.check_native("launch_app", "Claude", &insp).is_err());
        assert!(pin.check_native("launch_app", "Safari", &insp).is_err());
        assert!(
            pin.check_native("open_url", "https://example.com", &insp)
                .is_err()
        );
    }

    #[test]
    fn cases_20_to_21_exit_relaunch_and_pid_reuse() {
        let pin = pin_claude_and_codex();

        let mut relaunched = claude_snap();
        relaunched.pid = 55555;
        relaunched.start_usec = 1_700_000_999_000_000;
        let insp = FakeInspector::new(vec![relaunched.clone(), codex_snap()], Some(55555));
        assert!(pin.is_pid_allowed(55555, &insp).is_err());
        assert!(pin.is_pid_allowed(33328, &insp).is_ok());

        let dead_insp = FakeInspector::new(vec![relaunched], Some(55555));
        let summary = pin.summary_with(&dead_insp);
        assert_eq!(summary.alive_count, 0);
        assert!(summary.all_exited);
        assert_eq!(
            summary.note.as_deref(),
            Some("pin: all pinned processes exited")
        );

        let mut reused = claude_snap();
        reused.start_usec += 12345;
        let reuse_insp = FakeInspector::new(vec![reused], Some(47498));
        let err = pin.is_pid_allowed(47498, &reuse_insp).unwrap_err();
        assert!(err.contains("PID reused"));
    }

    #[test]
    fn case_22_missing_app_fails_startup() {
        let res = resolve_from_snapshots(
            &[],
            &["com.anthropic.claudefordesktop".into(), "warp".into()],
            &[claude_snap(), finder_snap()],
            99999,
        );
        let err = res.unwrap_err();
        assert!(err.contains("warp"));
        assert!(err.contains("no matching running application"));
    }

    #[test]
    fn cases_23_to_24_helper_descendants() {
        let pin = pin_claude_and_codex();
        let insp = FakeInspector::new(
            vec![claude_snap(), claude_helper_snap(), spawned_shell_snap()],
            Some(47498),
        );

        assert!(pin.is_pid_allowed(47510, &insp).is_ok());
        let err = pin.is_pid_allowed(47999, &insp).unwrap_err();
        assert!(err.contains("outside pinned bundle"));
    }

    #[test]
    fn cases_25_to_26_dialogs_refused() {
        let pin = pin_claude_and_codex();
        let panel = open_save_panel_snap();
        let tcc = tcc_dialog_snap();
        let sec = security_agent_snap();
        let insp = FakeInspector::new(
            vec![claude_snap(), panel.clone(), tcc.clone(), sec.clone()],
            Some(47498),
        );

        assert!(
            pin.check_pointer_target("click", 300.0, 300.0, Some(&owner_for(&panel, 0)), &insp)
                .is_err()
        );
        let insp_panel_front = FakeInspector::new(vec![claude_snap(), panel.clone()], Some(47498))
            .with_front_window(owner_for(&panel, 0));
        assert!(
            pin.check_keyboard("text", None, &[], &insp_panel_front)
                .is_err()
        );

        assert!(
            pin.check_pointer_target("click", 300.0, 300.0, Some(&owner_for(&tcc, 0)), &insp)
                .is_err()
        );
        assert!(
            pin.check_pointer_target("click", 300.0, 300.0, Some(&owner_for(&sec, 0)), &insp)
                .is_err()
        );
    }

    #[test]
    fn cases_27_to_28_attach_compatibility() {
        let pin = pin_claude_and_codex();
        let insp = FakeInspector::new(vec![claude_snap(), codex_snap()], Some(47498));
        let pinned_summary = pin.summary_with(&insp);

        let other_pin = resolve_from_snapshots(&[47498], &[], &[claude_snap()], 99999)
            .unwrap()
            .unwrap()
            .summary_with(&insp);

        assert!(check_pin_compatibility(Some(&pinned_summary), None).is_err());
        assert!(check_pin_compatibility(Some(&pinned_summary), Some(&other_pin)).is_err());
        assert!(check_pin_compatibility(Some(&pinned_summary), Some(&pinned_summary)).is_ok());
        assert!(check_pin_compatibility(None, Some(&pinned_summary)).is_ok());
    }

    #[test]
    fn case_29_dry_run_refusals() {
        use crate::control::{Action, Update};
        let pin = pin_claude_and_codex();
        let insp = FakeInspector::new(vec![claude_snap(), finder_snap()], Some(901));

        assert!(
            check_dry_run_update_with(
                &pin,
                &Update::SemanticAction {
                    intent: "launch_app".into(),
                    target: "Safari".into(),
                    expected_effect: "open Safari".into(),
                },
                Some(47498),
                &insp,
            )
            .is_err()
        );
        assert!(
            check_dry_run_update_with(
                &pin,
                &Update::SemanticAction {
                    intent: "open_url".into(),
                    target: "https://example.com".into(),
                    expected_effect: "open url".into(),
                },
                Some(47498),
                &insp,
            )
            .is_err()
        );
        assert!(
            check_dry_run_update_with(
                &pin,
                &Update::Ready(Action::Text("secret".into())),
                Some(901),
                &insp,
            )
            .is_err()
        );
        let pinned_insp = FakeInspector::new(vec![claude_snap()], Some(47498));
        assert!(
            check_dry_run_update_with(
                &pin,
                &Update::Ready(Action::Key {
                    chord: vec!["Cmd".into(), "c".into()]
                }),
                Some(47498),
                &pinned_insp,
            )
            .is_ok()
        );
        assert!(
            check_dry_run_update_with(
                &pin,
                &Update::Ready(Action::Key {
                    chord: vec!["Cmd".into(), "Tab".into()]
                }),
                Some(47498),
                &pinned_insp,
            )
            .is_err()
        );
    }

    #[test]
    fn cases_15_to_16_holds_refused_and_releases_always_allowed() {
        let pin = pin_claude_and_codex();
        let non_pinned_front = FakeInspector::new(vec![claude_snap(), finder_snap()], Some(901));

        // Case 15: Hold (press_group) key down while non-pinned app is frontmost -> refused
        assert!(
            pin.check_keyboard("key", Some("Shift"), &[], &non_pinned_front)
                .is_err()
        );

        // Case 16: Release/cleanup edges bypass the pin gate even when focus moved elsewhere.
        // Model the motor-layer rule directly: pressed == false is always allowed, pressed == true is gated.
        let gate_key_edge =
            |pressed: bool, key: &str, insp: &dyn ProcessInspector| -> Result<(), PinDenial> {
                if !pressed {
                    return Ok(());
                }
                pin.check_keyboard("key", Some(key), &[], insp)
            };
        let gate_button_edge = |pressed: bool,
                                owner: Option<&WindowOwner>,
                                insp: &dyn ProcessInspector|
         -> Result<(), PinDenial> {
            if !pressed {
                return Ok(());
            }
            pin.check_pointer_target("click", 812.0, 344.0, owner, insp)
        };
        let finder_w = owner_for(&finder_snap(), 0);
        assert!(gate_key_edge(true, "Shift", &non_pinned_front).is_err());
        assert!(gate_key_edge(false, "Shift", &non_pinned_front).is_ok());
        assert!(gate_button_edge(true, Some(&finder_w), &non_pinned_front).is_err());
        assert!(gate_button_edge(false, Some(&finder_w), &non_pinned_front).is_ok());
    }

    #[test]
    fn hud_pinned_status_formatting_and_cli_flags() {
        use clap::Parser;
        let pin = pin_claude_and_codex();
        let insp = FakeInspector::new(vec![claude_snap(), codex_snap()], Some(47498));
        let summary = pin.summary_with(&insp);

        let idle = crate::overlay::hud_control::format_idle_status_with_pin(
            Some("click"),
            Some(std::time::Duration::from_secs(4)),
            Some(&summary),
        );
        assert_eq!(idle, "Armed / Idle · Pinned: 2 apps · Last: click · 4s ago");

        let active = crate::overlay::hud_control::format_active_status_with_pin(
            Some("click"),
            Some(&summary),
        );
        assert_eq!(active, "Working · click… · Pinned: 2 apps");

        let dead = pin.summary_with(&FakeInspector::new(vec![], None));
        let dead_idle =
            crate::overlay::hud_control::format_idle_status_with_pin(None, None, Some(&dead));
        assert_eq!(dead_idle, "Armed / Idle · Pinned: 0/2 apps (all exited)");

        let cli = crate::cli::Cli::try_parse_from([
            "deskdive",
            "mcp",
            "--allow-pid",
            "47498,33328",
            "--allow-apps",
            "com.anthropic.claudefordesktop,com.openai.codex",
        ])
        .unwrap();
        assert_eq!(cli.allow_pids, vec![47498, 33328]);
        assert_eq!(
            cli.allow_apps,
            vec!["com.anthropic.claudefordesktop", "com.openai.codex"]
        );
        assert_eq!(
            cli.pin_args(),
            vec![
                "--allow-pid",
                "47498,33328",
                "--allow-apps",
                "com.anthropic.claudefordesktop,com.openai.codex"
            ]
        );

        let hud_cli = crate::cli::Cli::try_parse_from([
            "deskdive",
            "hud-session",
            "run",
            "--allow-apps",
            "Claude",
        ])
        .unwrap();
        assert_eq!(hud_cli.allow_apps, vec!["Claude"]);
    }

    #[test]
    fn case_19_oncelock_immutability() {
        let lock: OnceLock<PinSet> = OnceLock::new();
        let pin1 = pin_claude_and_codex();
        let pin2 = resolve_from_snapshots(&[901], &[], &[finder_snap()], 99999)
            .unwrap()
            .unwrap();
        assert!(lock.set(pin1.clone()).is_ok());
        assert!(lock.set(pin2).is_err());
        assert_eq!(lock.get(), Some(&pin1));
    }
}
