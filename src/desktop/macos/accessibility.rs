//! AX objects stay on the caller's native worker, including all CF releases.
use super::*;
use crate::desktop::semantic::ax::Element;
use core_graphics::display::{CFArrayGetCount, CFArrayGetValueAtIndex};

unsafe extern "C" {
    fn AXUIElementCopyAttributeValues(
        element: CFRef,
        attribute: CFRef,
        index: isize,
        max_values: isize,
        values: *mut CFRef,
    ) -> i32;
    fn CFArrayGetTypeID() -> usize;
    fn CFRetain(value: CFRef) -> CFRef;
}

pub(in crate::desktop) fn trusted() -> bool {
    unsafe { AXIsProcessTrusted() != 0 }
}

pub(in crate::desktop) fn check_trust() -> Result<(), ProtectedEntryReason> {
    protected::check_trust(unsafe { IsSecureEventInputEnabled() != 0 }, trusted())
}

fn identity(
    focus: &Foreground<OwnedCF>,
    bundle: bool,
) -> Result<WindowIdentity, ProtectedEntryReason> {
    let app = if bundle {
        screen::bundle_id(focus.pid).ok_or(QueryFailed)?
    } else {
        focus.application.clone()
    };
    Ok(WindowIdentity {
        id: focus.window_id.to_string(),
        app: Some(app),
        process_id: Some(focus.pid as u32),
        lifetime: None,
    })
}

pub(in crate::desktop) fn entry(
    bundle: bool,
) -> Result<(TextEntryEvidence, WindowIdentity), ProtectedEntryReason> {
    check_trust()?;
    let _pool = objc::Pool::new();
    let system = OwnedCF::system()?;
    let (app, before) = system.foreground()?;
    let app_focus = app.focused_control(&before);
    let system_focus = match system.focused_control(&before) {
        // On macOS 27 headless worker threads, system-wide AXFocusedUIElement can
        // return kAXErrorCannotComplete (-25204) while per-PID AX succeeds.
        // Never downgrade a Protected (SecureField/SecureInput) finding.
        Err(QueryFailed)
            if !matches!(
                app_focus,
                Err(ProtectedEntryReason::SecureField | ProtectedEntryReason::SecureInput)
            ) =>
        {
            match &app_focus {
                Ok(Some(ctrl)) => Ok(Some(ctrl.retain_clone())),
                Ok(None) => Ok(None),
                Err(err) => Err(*err),
            }
        }
        other => other,
    };
    let (_, after) = system.foreground()?;
    check_trust()?;
    let window = identity(&before, bundle)?;
    let mut evidence = protected::merge_focus(before, system_focus, app_focus, after);
    if let TextEntryEvidence::UnknownFocus { application, .. } = &mut evidence {
        application.clone_from(window.app.as_ref().ok_or(QueryFailed)?);
    }
    Ok((evidence, window))
}

pub(in crate::desktop) fn root(
    screens: &[Screen],
    bundle: bool,
) -> Result<(WindowIdentity, impl Element), ProtectedEntryReason> {
    check_trust()?;
    let _pool = objc::Pool::new();
    let (_, focus) = OwnedCF::system()?.foreground_for_snapshot()?;
    let window = identity(&focus, bundle)?;
    Ok((
        window,
        Node {
            element: focus.window,
            pid: focus.pid,
            screens,
        },
    ))
}

pub(in crate::desktop) fn page_root(
    screens: &[Screen],
) -> Result<
    (
        WindowIdentity,
        impl crate::desktop::semantic::page::PageElement + '_,
    ),
    ProtectedEntryReason,
> {
    check_trust()?;
    let _pool = objc::Pool::new();
    let (_, focus) = OwnedCF::system()?.foreground_for_snapshot()?;
    let window = identity(&focus, false)?;
    Ok((
        window,
        Node {
            element: focus.window,
            pid: focus.pid,
            screens,
        },
    ))
}

struct Node<'a> {
    element: OwnedCF,
    pid: i32,
    screens: &'a [Screen],
}

impl crate::desktop::semantic::page::PageElement for Node<'_> {
    fn role(&self) -> Option<String> {
        self.element.string(c"AXRole").ok().flatten()
    }

    fn is_protected(&self, role: &str) -> bool {
        let subrole = self.element.string(c"AXSubrole");
        protected::check_roles(
            Some(role),
            subrole.as_ref().map(|s| s.as_deref()).map_err(|e| *e),
        )
        .is_err()
    }

    fn title(&self) -> Option<String> {
        self.element.long_string(c"AXTitle", 2048).ok().flatten()
    }

    fn description(&self) -> Option<String> {
        self.element
            .long_string(c"AXDescription", 2048)
            .ok()
            .flatten()
    }

    fn static_text_value(&self) -> Option<String> {
        self.element.long_string(c"AXValue", 8192).ok().flatten()
    }

    fn heading_level(&self) -> Option<u8> {
        self.element
            .int_value(c"AXValue")
            .ok()
            .flatten()
            .and_then(|v| u8::try_from(v).ok())
            .filter(|&v| (1..=6).contains(&v))
    }

    fn url(&self) -> Option<String> {
        self.element
            .url_string(c"AXURL")
            .ok()
            .flatten()
            .or_else(|| self.element.url_string(c"AXDocument").ok().flatten())
    }

    fn bounds(&self, can_continue: impl FnOnce() -> bool) -> Option<Rect> {
        Element::bounds(self, can_continue)
    }

    fn children(&self, limit: usize, can_continue: impl FnMut() -> bool) -> Vec<Self> {
        Element::children(self, limit, can_continue).unwrap_or_default()
    }

    fn expanded(&self) -> Option<bool> {
        self.element
            .bool_value(c"AXExpanded")
            .ok()
            .flatten()
            .or_else(|| self.element.bool_value(c"AXDisclosed").ok().flatten())
            .or_else(|| {
                let role = self.role()?;
                if !matches!(
                    role.as_str(),
                    "AXDisclosureTriangle" | "AXOutlineRow" | "AXDisclosureGroup"
                ) {
                    return None;
                }
                self.element
                    .int_value(c"AXValue")
                    .ok()
                    .flatten()
                    .and_then(|v| match v {
                        0 => Some(false),
                        1 => Some(true),
                        _ => None,
                    })
            })
    }
}

impl Element for Node<'_> {
    fn string(&self, name: &CStr) -> Result<Option<String>, ProtectedEntryReason> {
        self.element.string(name)
    }

    fn bounds(&self, can_continue: impl FnOnce() -> bool) -> Option<Rect> {
        screen::pixel_bounds(self.screens, self.element.frame(can_continue).ok()?)
    }

    fn children(
        &self,
        limit: usize,
        mut can_continue: impl FnMut() -> bool,
    ) -> Result<Vec<Self>, ProtectedEntryReason> {
        unsafe {
            let key = CFStringCreateWithCString(std::ptr::null(), c"AXChildren".as_ptr(), UTF8);
            if key.is_null() {
                return Err(QueryFailed);
            }
            let key = OwnedCF(key);
            let mut array = std::ptr::null();
            let status = AXUIElementCopyAttributeValues(
                self.element.0,
                key.0,
                0,
                limit.try_into().map_err(|_| QueryFailed)?,
                &mut array,
            );
            let array =
                match protected::ax_attribute(status, (!array.is_null()).then(|| OwnedCF(array))) {
                    Ok(Some(array)) if CFGetTypeID(array.0) == CFArrayGetTypeID() => array,
                    Ok(None) | Err(ProtectedEntryReason::Unsupported) => return Ok(Vec::new()),
                    _ => return Err(QueryFailed),
                };
            let count = CFArrayGetCount(array.0.cast());
            if count < 0 || count as usize > limit {
                return Err(QueryFailed);
            }
            let mut children = Vec::new();
            for i in 0..count {
                if !can_continue() {
                    break;
                }
                let value = CFArrayGetValueAtIndex(array.0.cast(), i);
                if value.is_null() {
                    return Err(QueryFailed);
                }
                // Array items are borrowed. Each queued child owns one retain.
                let element = OwnedCF(CFRetain(value)).element()?;
                if element.pid()? != self.pid {
                    return Err(QueryFailed);
                }
                children.push(Self { element, ..*self });
            }
            Ok(children)
        }
    }
}
