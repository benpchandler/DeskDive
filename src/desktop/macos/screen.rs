//! Quartz places screens in points. The model, frame and HUD use backing pixels.
use super::objc::{Pool, class, msg};
use super::*;
use core_graphics::image::CGImage;
use core_graphics::{
    base::{kCGBitmapByteOrder32Big, kCGImageAlphaPremultipliedLast},
    color_space::CGColorSpace,
    context::CGContext,
    display::{CFArray, CGDisplay, CGSize},
    window,
};
use foreign_types::ForeignType;
use std::ffi::{CStr, c_char};
use std::ptr::NonNull;

#[derive(Clone, Copy)]
pub(crate) struct Screen {
    pub(crate) points: CGRect,
    pub(crate) pixels: Rect,
    pub(crate) scale: f64,
    pub(crate) id: u32,
    primary: bool,
}

impl Screen {
    pub(crate) fn info(&self) -> MonitorInfo {
        MonitorInfo {
            id: self.id.to_string(),
            bounds: self.pixels,
            primary: self.primary,
            scale_factor: self.scale,
            work_area: None,
        }
    }

    pub(crate) fn to_point(self, x: i32, y: i32) -> CGPoint {
        CGPoint::new(
            self.points.origin.x + f64::from(x - self.pixels.x) / self.scale,
            self.points.origin.y + f64::from(y - self.pixels.y) / self.scale,
        )
    }

    pub(super) fn to_pixels(self, p: CGPoint) -> (i32, i32) {
        (
            self.pixels.x + ((p.x - self.points.origin.x) * self.scale).floor() as i32,
            self.pixels.y + ((p.y - self.points.origin.y) * self.scale).floor() as i32,
        )
    }
}

// Preserve adjacent display edges. Multiplying a global origin by the local
// scale would overlap a 1x screen immediately to the right of a Retina screen.
fn layout(screens: &mut [Screen], horizontal: bool) {
    let axis = |s: &Screen| {
        let r = s.points;
        if horizontal {
            (r.origin.x, r.size.width)
        } else {
            (r.origin.y, r.size.height)
        }
    };
    screens.sort_by(|a, b| axis(a).0.total_cmp(&axis(b).0));
    let mut offsets = Vec::new();
    let mut origin = 0;
    for s in &mut *screens {
        let (start, size) = axis(s);
        let shift = offsets
            .iter()
            .filter_map(|&(end, offset)| (end <= start).then_some(offset))
            .fold(0., f64::max);
        let pixel = (start + shift).round() as i32;
        if s.primary {
            origin = pixel;
        }
        if horizontal {
            s.pixels.x = pixel;
        } else {
            s.pixels.y = pixel;
        }
        offsets.push((start + size, shift + size * (s.scale - 1.)));
    }
    for s in screens {
        if horizontal {
            s.pixels.x -= origin;
        } else {
            s.pixels.y -= origin;
        }
    }
}

pub(crate) fn screens() -> Result<Vec<Screen>, DesktopError> {
    let mut screens = Vec::new();
    for id in CGDisplay::active_displays()
        .map_err(|e| DesktopError::Unavailable(format!("CGGetActiveDisplayList ({e})")))?
    {
        let d = CGDisplay::new(id);
        if d.mirrors_display() != 0 {
            continue;
        }
        let points = d.bounds();
        let mode = d
            .display_mode()
            .ok_or_else(|| DesktopError::Unavailable(format!("CGDisplayCopyDisplayMode ({id})")))?;
        let scale = mode.pixel_width() as f64 / mode.width() as f64;
        screens.push(Screen {
            id,
            primary: d.is_main(),
            points,
            scale,
            pixels: Rect {
                x: 0,
                y: 0,
                width: (points.size.width * scale).round() as u32,
                height: (points.size.height * scale).round() as u32,
            },
        });
    }
    if screens.is_empty() {
        return Err(DesktopError::Unavailable(
            "CGGetActiveDisplayList (empty)".into(),
        ));
    }
    layout(&mut screens, true);
    layout(&mut screens, false);
    screens.sort_by_key(|s| (!s.primary, s.id));
    Ok(screens)
}

#[repr(C)]
struct Screenshot {
    display: u32,
    width: u32,
    height: u32,
    image: Option<NonNull<core_graphics::sys::CGImage>>,
}

impl Screenshot {
    fn new(screen: &Screen) -> Self {
        Self {
            display: screen.id,
            width: screen.pixels.width,
            height: screen.pixels.height,
            image: None,
        }
    }

    fn take_image(&mut self) -> Option<CGImage> {
        // A successful bridge call transfers one retained reference.
        self.image
            .take()
            .map(|image| unsafe { CGImage::from_ptr(image.as_ptr()) })
    }
}

impl Drop for Screenshot {
    fn drop(&mut self) {
        drop(self.take_image());
    }
}

unsafe extern "C" {
    fn dd_has_screenshots() -> bool;
    fn dd_screenshots(
        screens: *mut Screenshot,
        count: usize,
        ids: *const u32,
        excluded_count: usize,
        generation: u64,
        failed_display: *mut u32,
    ) -> i64;
    fn dd_stream_try_capture(
        display_id: u32,
        width: u32,
        height: u32,
        excluded_ids: *const u32,
        excluded_count: usize,
        generation: u64,
        rgba_out: *mut u8,
        rgba_len: usize,
    ) -> i32;
    fn dd_stream_stop();
}

static RESIDENT_HUD_CANVAS: Mutex<Option<(u32, [u32; 3])>> = Mutex::new(None);

pub(crate) fn set_resident_hud_canvas(pid: u32, canvas_window_id: u32) {
    set_resident_hud_windows(pid, [canvas_window_id, 0, 0]);
}

pub(crate) fn set_resident_hud_windows(pid: u32, window_ids: [u32; 3]) {
    if pid != 0
        && window_ids.iter().any(|&id| id != 0)
        && let Ok(mut slot) = RESIDENT_HUD_CANVAS.lock()
    {
        *slot = Some((pid, window_ids));
    }
}

pub(crate) fn clear_resident_hud_canvas() {
    if let Ok(mut slot) = RESIDENT_HUD_CANVAS.lock() {
        *slot = None;
    }
}

fn resident_hud_windows() -> Option<(u32, [u32; 3])> {
    RESIDENT_HUD_CANVAS.lock().ok().and_then(|slot| *slot)
}

pub(crate) fn current_hud_window_ids() -> [u32; 3] {
    HUD.lock()
        .ok()
        .and_then(|hud| hud.snapshot().map(|(ids, _)| ids))
        .unwrap_or([0; 3])
}

pub(crate) fn stop_resident_stream() {
    unsafe { dd_stream_stop() };
}

fn is_resident_hud_canvas(pid: i32, id: u32) -> bool {
    pid > 0
        && id != 0
        && resident_hud_windows().is_some_and(|(rpid, ids)| rpid == pid as u32 && ids.contains(&id))
}

fn is_resident_hud_pid(pid: i32) -> bool {
    pid > 0 && resident_hud_windows().is_some_and(|(rpid, _)| rpid == pid as u32)
}

use super::filter::{FilterCacheState, active_ids};

#[unsafe(no_mangle)]
extern "C" fn dd_filter_covers(old: FilterCacheState, next: FilterCacheState) -> bool {
    old.covers(next)
}

#[unsafe(no_mangle)]
extern "C" fn dd_hud_window_retired(generation: u64, id: u32) -> bool {
    HUD.lock()
        .is_ok_and(|hud| hud.window_retired(generation, id))
}

#[unsafe(no_mangle)]
extern "C" fn dd_hud_filter_current(key: FilterCacheState) -> bool {
    HUD.lock()
        .is_ok_and(|hud| hud.post_capture_covered((key.ids, key.generation)))
}

fn screenshots(
    screens: &mut [Screenshot],
    ids: [u32; 3],
    generation: u64,
) -> Result<(), DesktopError> {
    let (ids, count) = active_ids(ids);
    let mut failed_display = 0;
    // The bridge copies its inputs and transfers images only when the batch succeeds.
    let status = unsafe {
        dd_screenshots(
            screens.as_mut_ptr(),
            screens.len(),
            ids.as_ptr(),
            count,
            generation,
            &mut failed_display,
        )
    };
    let message = match (status, failed_display) {
        (i64::MIN, _) => "ScreenCaptureKit: incomplete HUD window exclusion".into(),
        (0, 0) => return Ok(()),
        (status, 0) => format!("ScreenCaptureKit capture (error {status})"),
        (status, display) => format!("ScreenCaptureKit display {display} (error {status})"),
    };
    Err(DesktopError::Backend(message))
}

pub(crate) fn capture_capabilities() -> (bool, bool) {
    if !ScreenCaptureAccess.preflight() {
        return (false, false);
    }
    // Do not synchronously capture on the AppKit thread during HUD setup.
    if unsafe { dd_has_screenshots() } {
        return (true, true);
    }
    let sample = CGRect::new(&CGPoint::default(), &CGSize::new(1., 1.));
    let direct = CGDisplay::main().image_for_rect(sample).is_some();
    let filtered = window::create_window_list(window::kCGWindowListOptionOnScreenOnly, 0)
        .and_then(|ids| {
            window::create_image_from_array(
                sample,
                ids.into_untyped(),
                window::kCGWindowImageBestResolution,
            )
        })
        .is_some();
    (direct, filtered)
}

pub(super) fn capture(screens: &[Screen], bounds: Rect) -> Result<RgbaImage, DesktopError> {
    capture_inner(screens, bounds, None)
}

pub(super) fn capture_scaled(
    screens: &[Screen],
    bounds: Rect,
    target_size: (u32, u32),
) -> Result<RgbaImage, DesktopError> {
    capture_inner(screens, bounds, Some(target_size))
}

fn is_sck_recoverable(err: &DesktopError) -> bool {
    matches!(
        err,
        DesktopError::Backend(msg) if msg.contains("error 60") || msg.contains("error 4097")
    )
}

/// Silent last-resort macOS display capture via `/usr/sbin/screencapture -x` when
/// ScreenCaptureKit times out (`error 60`). Never flashes UI or writes to Desktop.
fn screencapture_cli_fallback(
    screens: &[Screen],
    bounds: Rect,
    target_size: Option<(u32, u32)>,
) -> Result<RgbaImage, DesktopError> {
    let single = screens
        .iter()
        .enumerate()
        .find(|(_, s)| s.pixels == bounds)
        .ok_or_else(|| {
            DesktopError::Backend(
                "ScreenCaptureKit timeout fallback only supports single display".into(),
            )
        })?;
    let display_idx = single.0 + 1; // screencapture -D is 1-based
    let tmp = std::env::temp_dir().join(format!(
        "deskdive-fb-{}-{}.png",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    struct Cleanup(std::path::PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }
    let _cleanup = Cleanup(tmp.clone());
    let status = std::process::Command::new("/usr/sbin/screencapture")
        .args(["-x", "-t", "png", "-D", &display_idx.to_string()])
        .arg(&tmp)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map_err(|e| DesktopError::Backend(format!("screencapture fallback failed: {e}")))?;
    if !status.success() {
        return Err(DesktopError::Backend(format!(
            "screencapture fallback exited with {status}"
        )));
    }
    let img = image::open(&tmp)
        .map_err(|e| DesktopError::Backend(format!("screencapture decode failed: {e}")))?
        .to_rgba8();
    let img = if let Some((tw, th)) = target_size
        && tw > 0
        && th > 0
        && (tw != img.width() || th != img.height())
    {
        image::imageops::resize(&img, tw, th, image::imageops::FilterType::Triangle)
    } else if img.width() != bounds.width || img.height() != bounds.height {
        image::imageops::resize(
            &img,
            bounds.width,
            bounds.height,
            image::imageops::FilterType::Triangle,
        )
    } else {
        img
    };
    Ok(img)
}

fn capture_displays_with_recovery(
    screens: &[Screen],
    bounds: Rect,
    target_size: Option<(u32, u32)>,
    excluded: [u32; 3],
    generation: u64,
    use_stream: bool,
    check_access: impl Fn() -> Result<(), DesktopError>,
) -> Result<RgbaImage, DesktopError> {
    match capture_displays(
        screens,
        bounds,
        target_size,
        excluded,
        generation,
        use_stream,
    ) {
        Ok(frame) => Ok(frame),
        Err(err) => {
            check_access()?;
            if !is_sck_recoverable(&err) {
                return Err(err);
            }
            // Stop any conflicting resident SCStream and fall back cleanly without restarting it.
            unsafe { dd_stream_stop() };
            if let Ok(fb) = screencapture_cli_fallback(screens, bounds, target_size) {
                return Ok(fb);
            }
            std::thread::sleep(std::time::Duration::from_millis(60));
            capture_displays(screens, bounds, target_size, excluded, generation, false)
        }
    }
}

fn capture_inner(
    screens: &[Screen],
    bounds: Rect,
    target_size: Option<(u32, u32)>,
) -> Result<RgbaImage, DesktopError> {
    let check_access = || require_permission(ScreenCaptureAccess.preflight(), "Screen Recording");
    check_access()?;
    let before =
        HUD.lock().unwrap().snapshot().ok_or_else(|| {
            DesktopError::Backend("HUD window IDs unavailable for capture".into())
        })?;
    let (local_ids, generation) = before;
    // MCP/CLI processes have no local overlay windows. Exclude the resident
    // hud-session pill/panel/canvas by the IDs last advertised on hud_progress.
    let excluded = if local_ids == [0; 3] {
        resident_hud_windows()
            .map(|(_, ids)| ids)
            .unwrap_or(local_ids)
    } else {
        local_ids
    };
    // One-shot capture inside MCP/CLI processes avoids competing with hud-session's SCStream.
    let frame = capture_displays_with_recovery(
        screens,
        bounds,
        target_size,
        excluded,
        generation,
        false,
        check_access,
    )?;
    if excluded != [0; 3] && local_ids == [0; 3] {
        let still = resident_hud_windows().map(|(_, ids)| ids).unwrap_or([0; 3]);
        if still != [0; 3] && !super::filter::covers_ids(excluded, still) {
            return Err(DesktopError::Backend(
                "HUD windows changed during capture".into(),
            ));
        }
        return Ok(frame);
    }
    if !HUD.lock().unwrap().post_capture_covered(before) {
        return Err(DesktopError::Backend(
            "HUD windows changed during capture".into(),
        ));
    }
    Ok(frame)
}

/// Capture on behalf of a resident hud-session process, returning (image, warm_stream).
/// Excludes this process's own HUD windows and reuses the resident ScreenCaptureKit stream
/// when available, waiting briefly on cold start instead of colliding with one-shot SCK.
pub(crate) fn capture_for_hud_session(
    display_id: u32,
    bounds: Rect,
    target_size: Option<(u32, u32)>,
) -> Result<(RgbaImage, bool), DesktopError> {
    let check_access = || require_permission(ScreenCaptureAccess.preflight(), "Screen Recording");
    check_access()?;
    let displays = screens()?;
    // On cold HUD startup (e.g. creating the active edge-border window concurrently with
    // the first observe), the HUD window set can settle mid-capture. Retry once with the
    // settled exclusion set inside hud-session instead of failing back to the MCP process.
    for hud_retry in 0..4 {
        let before = HUD.lock().unwrap().snapshot().ok_or_else(|| {
            DesktopError::Backend("HUD window IDs unavailable for capture".into())
        })?;
        let (excluded, generation) = before;
        let mut warm = false;
        let frame = {
            let single = displays
                .iter()
                .find(|s| s.id == display_id && s.pixels == bounds);
            let fast = if unsafe { dd_has_screenshots() }
                && let Some(single) = single
            {
                let (tw, th) = target_size
                    .filter(|&(w, h)| w > 0 && h > 0 && (w < bounds.width || h < bounds.height))
                    .unwrap_or((bounds.width, bounds.height));
                let (ids, count) = active_ids(excluded);
                let byte_len = (tw as usize).saturating_mul(th as usize).saturating_mul(4);
                let mut buf = vec![0u8; byte_len];
                let mut captured = None;
                // First try is immediate when warm; if cold-starting or resizing (rc == 1),
                // wait up to ~625ms for the first SCStream frame so we warm the stream once
                // instead of tearing it down and colliding with one-shot SCK.
                for attempt in 0..25 {
                    let rc = unsafe {
                        dd_stream_try_capture(
                            single.id,
                            tw,
                            th,
                            ids.as_ptr(),
                            count,
                            generation,
                            buf.as_mut_ptr(),
                            buf.len(),
                        )
                    };
                    if rc == 0 {
                        if let Some(img) = RgbaImage::from_raw(tw, th, buf) {
                            warm = attempt == 0;
                            captured = Some(img);
                        }
                        break;
                    }
                    if rc < 0 {
                        break;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(25));
                }
                captured
            } else {
                None
            };
            match fast {
                Some(img) => img,
                None => {
                    // Stop any in-flight stream and fall back to one-shot SCK without restarting it.
                    unsafe { dd_stream_stop() };
                    capture_displays_with_recovery(
                        &displays,
                        bounds,
                        target_size,
                        excluded,
                        generation,
                        false,
                        check_access,
                    )?
                }
            }
        };
        if HUD.lock().unwrap().post_capture_covered(before) {
            return Ok((frame, warm));
        }
        if hud_retry + 1 < 4 {
            std::thread::sleep(std::time::Duration::from_millis(40));
            continue;
        }
    }
    Err(DesktopError::Backend(
        "HUD windows changed during capture".into(),
    ))
}

fn capture_displays(
    screens: &[Screen],
    bounds: Rect,
    target_size: Option<(u32, u32)>,
    excluded: [u32; 3],
    generation: u64,
    use_stream: bool,
) -> Result<RgbaImage, DesktopError> {
    let selected = screens
        .iter()
        .filter(|s| bounds.contains(s.pixels.x, s.pixels.y));
    if unsafe { dd_has_screenshots() } {
        // Fast path: resident SCStream latest-frame buffer for single-display capture.
        if use_stream {
            let mut iter = selected.clone();
            if let (Some(single), None) = (iter.next(), iter.next())
                && single.pixels == bounds
            {
                let (tw, th) = target_size
                    .filter(|&(w, h)| w > 0 && h > 0 && (w < bounds.width || h < bounds.height))
                    .unwrap_or((bounds.width, bounds.height));
                let (ids, count) = active_ids(excluded);
                let byte_len = (tw as usize).saturating_mul(th as usize).saturating_mul(4);
                let mut buf = vec![0u8; byte_len];
                let rc = unsafe {
                    dd_stream_try_capture(
                        single.id,
                        tw,
                        th,
                        ids.as_ptr(),
                        count,
                        generation,
                        buf.as_mut_ptr(),
                        buf.len(),
                    )
                };
                if rc == 0
                    && let Some(img) = RgbaImage::from_raw(tw, th, buf)
                {
                    return Ok(img);
                }
            }
        }
        if let Some((tw, th)) = target_size
            && tw > 0
            && th > 0
            && (tw < bounds.width || th < bounds.height)
        {
            let mut iter = selected.clone();
            if let (Some(single), None) = (iter.next(), iter.next())
                && single.pixels == bounds
            {
                let mut request = Screenshot {
                    display: single.id,
                    width: tw,
                    height: th,
                    image: None,
                };
                screenshots(std::slice::from_mut(&mut request), excluded, generation)?;
                let image = request.take_image().ok_or_else(|| {
                    DesktopError::Backend(format!("Missing ScreenCaptureKit display {}", single.id))
                })?;
                if image.width() != tw as usize || image.height() != th as usize {
                    return Err(DesktopError::Backend(format!(
                        "ScreenCaptureKit display {} changed size during capture",
                        single.id
                    )));
                }
                let out_bounds = Rect {
                    x: 0,
                    y: 0,
                    width: tw,
                    height: th,
                };
                return compose(out_bounds, [Ok((out_bounds, image))]);
            }
        }
        let mut targets = selected.clone().map(Screenshot::new);
        let mut first = targets.next();
        let mut batch;
        let requests = if let Some(second) = targets.next() {
            batch = Vec::with_capacity(screens.len());
            batch.extend(first);
            batch.push(second);
            batch.extend(targets);
            batch.as_mut_slice()
        } else {
            first.as_mut_slice()
        };
        screenshots(requests, excluded, generation)?;
        return compose_screenshots(bounds, selected, requests);
    }

    let windows = if excluded != [0; 3] {
        // Window IDs are stored as pointer-sized values, not CFNumbers.
        let mut ids = window::create_window_list(window::kCGWindowListOptionOnScreenOnly, 0)
            .ok_or_else(|| DesktopError::Backend("CGWindowListCreate".into()))?
            .get_all_values();
        ids.retain(|id| !excluded.contains(&(*id as usize as u32)));
        Some(CFArray::from_copyable(&ids))
    } else {
        None
    };
    compose(
        bounds,
        selected.map(|s| {
            let image = if let Some(windows) = &windows {
                window::create_image_from_array(
                    s.points,
                    windows.to_untyped(),
                    window::kCGWindowImageBestResolution,
                )
            } else {
                CGDisplay::new(s.id).image()
            }
            .ok_or_else(|| DesktopError::Backend(format!("Quartz display capture ({})", s.id)))?;
            Ok((s.pixels, image))
        }),
    )
}

fn compose_screenshots<'a>(
    bounds: Rect,
    screens: impl Iterator<Item = &'a Screen>,
    requests: &mut [Screenshot],
) -> Result<RgbaImage, DesktopError> {
    compose(
        bounds,
        screens.zip(requests).map(|(screen, request)| {
            let image = request.take_image().ok_or_else(|| {
                DesktopError::Backend(format!("Missing ScreenCaptureKit display {}", screen.id))
            })?;
            if image.width() != screen.pixels.width as usize
                || image.height() != screen.pixels.height as usize
            {
                return Err(DesktopError::Backend(format!(
                    "ScreenCaptureKit display {} changed size during capture",
                    screen.id
                )));
            }
            Ok((screen.pixels, image))
        }),
    )
}

fn compose(
    bounds: Rect,
    images: impl IntoIterator<Item = Result<(Rect, CGImage), DesktopError>>,
) -> Result<RgbaImage, DesktopError> {
    let mut frame = RgbaImage::new(bounds.width, bounds.height);
    // The context borrows the frame allocation, and is dropped before the frame is returned.
    let context = CGContext::create_bitmap_context(
        Some(frame.as_mut_ptr().cast()),
        bounds.width as usize,
        bounds.height as usize,
        8,
        bounds.width as usize * 4,
        &CGColorSpace::create_device_rgb(),
        kCGBitmapByteOrder32Big | kCGImageAlphaPremultipliedLast,
    );
    for image in images {
        let (b, image) = image?;
        let offset = CGPoint::new(
            f64::from(b.x - bounds.x),
            f64::from(bounds.height) - f64::from(b.y - bounds.y) - f64::from(b.height),
        );
        context.draw_image(
            CGRect::new(&offset, &CGSize::new(b.width.into(), b.height.into())),
            &image,
        );
    }
    drop(context);
    Ok(frame)
}

unsafe extern "C" {
    fn CGRectMakeWithDictionaryRepresentation(value: CFRef, rect: *mut CGRect) -> bool;
}

// NSRunningApplication and its NSString are autoreleased. Copy the identifier
// while the calling thread's pool is still alive. Never substitute an owner name.
pub(super) fn bundle_id(pid: i32) -> Option<String> {
    if pid <= 0 {
        return None;
    }
    unsafe {
        let app = msg!(class(c"NSRunningApplication"), c"runningApplicationWithProcessIdentifier:", objc::Id, i32 => pid);
        if app.is_null() || msg!(app, c"processIdentifier", i32) != pid {
            return None;
        }
        let bundle = msg!(app, c"bundleIdentifier", objc::Id);
        let text = msg!(bundle, c"UTF8String", *const c_char);
        if text.is_null() {
            return None;
        }
        let id = CStr::from_ptr(text).to_str().ok()?;
        (!id.trim().is_empty()).then(|| id.to_owned())
    }
}

pub(crate) fn bundle_id_for_pid(pid: i32) -> Option<String> {
    let _pool = Pool::new();
    bundle_id(pid)
}

pub(crate) fn localized_name_for_pid(pid: i32) -> Option<String> {
    if pid <= 0 {
        return None;
    }
    let _pool = Pool::new();
    unsafe {
        let app = msg!(class(c"NSRunningApplication"), c"runningApplicationWithProcessIdentifier:", objc::Id, i32 => pid);
        if app.is_null() || msg!(app, c"processIdentifier", i32) != pid {
            return None;
        }
        let name = msg!(app, c"localizedName", objc::Id);
        let text = msg!(name, c"UTF8String", *const c_char);
        if text.is_null() {
            return None;
        }
        let s = CStr::from_ptr(text).to_str().ok()?.trim();
        (!s.is_empty()).then(|| s.to_owned())
    }
}

pub(crate) fn frontmost_app_pid() -> Option<i32> {
    let _pool = Pool::new();
    unsafe {
        let workspace = msg!(class(c"NSWorkspace"), c"sharedWorkspace", objc::Id);
        if workspace.is_null() {
            return None;
        }
        let front = msg!(workspace, c"frontmostApplication", objc::Id);
        if front.is_null() {
            return None;
        }
        let pid = msg!(front, c"processIdentifier", i32);
        (pid > 0).then_some(pid)
    }
}

/// Topmost non-click-through window owner under a Quartz point, using the same
/// occluder rules as `front_window` so both agree on click delivery.
pub(crate) fn owner_under_point(
    screens: &[Screen],
    point: CGPoint,
) -> Option<crate::control::pin::WindowOwner> {
    let _pool = Pool::new();
    let list = window::copy_window_info(
        window::kCGWindowListOptionOnScreenOnly | window::kCGWindowListExcludeDesktopElements,
        0,
    )?;
    for dict in &list {
        unsafe {
            let value = |key| CFDictionaryGetValue(*dict, key);
            let layer_ref = value(window::kCGWindowLayer.cast());
            if layer_ref.is_null() {
                return None;
            }
            let Some(rect) = window_rect(*dict) else {
                continue;
            };
            if !rect.contains(&point) {
                continue;
            }
            let layer = msg!(layer_ref, c"intValue", i32);
            let pid = msg!(value(window::kCGWindowOwnerPID.cast()), c"intValue", i32);
            let id = msg!(
                value(window::kCGWindowNumber.cast()),
                c"unsignedIntValue",
                u32
            );
            if layer != 0 {
                let own_canvas = id != 0
                    && pid > 0
                    && pid as u32 == std::process::id()
                    && HUD
                        .lock()
                        .ok()
                        .and_then(|h| h.snapshot())
                        .is_some_and(|(ids, _)| ids[0] == id);
                if own_canvas
                    || is_resident_hud_canvas(pid, id)
                    || allowlisted_overlay(*dict, screens, pid, id)
                {
                    continue;
                }
            }
            if pid <= 0 || id == 0 {
                return None;
            }
            let owner_name = {
                let text = msg!(
                    value(window::kCGWindowOwnerName.cast()),
                    c"UTF8String",
                    *const c_char
                );
                (!text.is_null()).then(|| CStr::from_ptr(text).to_string_lossy().into_owned())
            };
            let is_deskdive_hud = pid as u32 == std::process::id() || is_resident_hud_pid(pid);
            return Some(crate::control::pin::WindowOwner {
                pid,
                window_id: id,
                layer,
                owner_name,
                bundle_id: bundle_id(pid),
                is_deskdive_hud,
            });
        }
    }
    None
}

/// Frontmost visible layer-0 window owner for keyboard cross-check.
pub(crate) fn frontmost_window_owner_live() -> Option<crate::control::pin::WindowOwner> {
    let _pool = Pool::new();
    let list = window::copy_window_info(
        window::kCGWindowListOptionOnScreenOnly | window::kCGWindowListExcludeDesktopElements,
        0,
    )?;
    for dict in &list {
        unsafe {
            let value = |key| CFDictionaryGetValue(*dict, key);
            let layer_ref = value(window::kCGWindowLayer.cast());
            if layer_ref.is_null() {
                return None;
            }
            let layer = msg!(layer_ref, c"intValue", i32);
            if layer != 0 {
                continue;
            }
            let pid = msg!(value(window::kCGWindowOwnerPID.cast()), c"intValue", i32);
            let id = msg!(
                value(window::kCGWindowNumber.cast()),
                c"unsignedIntValue",
                u32
            );
            if pid <= 0 || id == 0 || window_rect(*dict).is_none() {
                continue;
            }
            let owner_name = {
                let text = msg!(
                    value(window::kCGWindowOwnerName.cast()),
                    c"UTF8String",
                    *const c_char
                );
                (!text.is_null()).then(|| CStr::from_ptr(text).to_string_lossy().into_owned())
            };
            let is_deskdive_hud = pid as u32 == std::process::id() || is_resident_hud_pid(pid);
            return Some(crate::control::pin::WindowOwner {
                pid,
                window_id: id,
                layer,
                owner_name,
                bundle_id: bundle_id(pid),
                is_deskdive_hud,
            });
        }
    }
    None
}

/// Live window bounds for currently pinned processes (used in desktop_observe metadata).
pub(crate) fn live_pinned_window_bounds() -> Vec<crate::control::pin::PinnedWindowBounds> {
    let Some(pin) = crate::control::pin::active() else {
        return Vec::new();
    };
    let Ok(displays) = screens() else {
        return Vec::new();
    };
    let _pool = Pool::new();
    let Some(list) = window::copy_window_info(
        window::kCGWindowListOptionOnScreenOnly | window::kCGWindowListExcludeDesktopElements,
        0,
    ) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for dict in &list {
        unsafe {
            let value = |key| CFDictionaryGetValue(*dict, key);
            let layer_ref = value(window::kCGWindowLayer.cast());
            if layer_ref.is_null() || msg!(layer_ref, c"intValue", i32) != 0 {
                continue;
            }
            let pid = msg!(value(window::kCGWindowOwnerPID.cast()), c"intValue", i32);
            let id = msg!(
                value(window::kCGWindowNumber.cast()),
                c"unsignedIntValue",
                u32
            );
            if pid <= 0 || id == 0 {
                continue;
            }
            if crate::control::pin::check_live_pid(pid).is_err() {
                continue;
            }
            let Some(rect) = window_rect(*dict) else {
                continue;
            };
            let Some(bounds) = pixel_bounds(&displays, rect) else {
                continue;
            };
            let pinned_info = pin.procs().iter().find(|p| p.pid == pid);
            let bundle = pinned_info
                .map(|p| p.bundle_id.clone())
                .or_else(|| bundle_id(pid))
                .unwrap_or_default();
            let app_name = pinned_info
                .map(|p| p.app_name.clone())
                .or_else(|| localized_name_for_pid(pid))
                .unwrap_or_else(|| format!("pid-{pid}"));
            out.push(crate::control::pin::PinnedWindowBounds {
                pid,
                window_id: id,
                bundle_id: bundle,
                app_name,
                bounds,
            });
        }
    }
    out
}

fn window_rect(dict: CFRef) -> Option<CGRect> {
    unsafe {
        let value = CFDictionaryGetValue(dict, window::kCGWindowBounds.cast());
        let mut rect = CGRect::default();
        (!value.is_null()
            && CGRectMakeWithDictionaryRepresentation(value, &mut rect)
            && rect.origin.x.is_finite()
            && rect.origin.y.is_finite()
            && rect.size.width.is_finite()
            && rect.size.height.is_finite()
            && !rect.is_empty())
        .then_some(rect)
    }
}

pub(super) fn pixel_bounds(screens: &[Screen], rect: CGRect) -> Option<Rect> {
    let screen = screens.iter().find(|s| s.points.is_intersects(&rect))?;
    let (x, y) = screen.to_pixels(rect.origin);
    Some(Rect {
        x,
        y,
        width: (rect.size.width * screen.scale).round() as u32,
        height: (rect.size.height * screen.scale).round() as u32,
    })
}

fn window_coverage(
    apps: &[String],
    intersects: Option<bool>,
    identify: impl FnOnce() -> Option<String>,
) -> AppCoverage {
    if apps.is_empty() || intersects == Some(false) {
        return AppCoverage::Covered;
    }
    if intersects.is_none() {
        return AppCoverage::Uncertain;
    }
    match identify() {
        Some(id) if !id.trim().is_empty() => {
            if semantic::app_excluded(apps, || Some(id)) {
                AppCoverage::Excluded
            } else {
                AppCoverage::Covered
            }
        }
        _ => AppCoverage::Uncertain,
    }
}

pub(super) fn app_coverage(source: Rect, apps: &[String]) -> AppCoverage {
    if apps.is_empty() {
        return AppCoverage::Covered;
    }
    let _pool = Pool::new();
    let Ok(displays) = screens() else {
        return AppCoverage::Uncertain;
    };
    let virtual_bounds = CoordinateMapper::new(displays.iter().map(Screen::info).collect())
        .and_then(|m| m.bounds(None));
    if !ScreenCaptureAccess.preflight()
        || !(displays.iter().any(|s| s.pixels == source) || virtual_bounds.ok() == Some(source))
    {
        return AppCoverage::Uncertain;
    }
    // Include untitled, floating and desktop windows. Test the whole display
    // in Quartz points, matching capture_displays' backing-pixel selection.
    let Some(list) = window::copy_window_info(window::kCGWindowListOptionOnScreenOnly, 0) else {
        return AppCoverage::Uncertain;
    };
    if list.is_empty() {
        return AppCoverage::Uncertain;
    }
    let mut coverage = AppCoverage::Covered;
    for dict in &list {
        let intersects = window_rect(*dict).map(|rect| {
            displays
                .iter()
                .any(|s| source.contains(s.pixels.x, s.pixels.y) && s.points.is_intersects(&rect))
        });
        match window_coverage(apps, intersects, || unsafe {
            let owner = CFDictionaryGetValue(*dict, window::kCGWindowOwnerPID.cast());
            bundle_id(msg!(owner, c"intValue", i32))
        }) {
            AppCoverage::Excluded => return AppCoverage::Excluded,
            AppCoverage::Uncertain => coverage = AppCoverage::Uncertain,
            AppCoverage::Covered => {}
        }
    }
    coverage
}

// Opt-in click-through overlay allowlist: bundle_id:WindowName per line in
// ~/.config/deskdive/overlay-allowlist.txt, or DESKDIVE_OVERLAY_ALLOWLIST
// (newline-separated) which overrides the file. Missing or unreadable means
// empty, which keeps the upstream fail-closed behavior.
fn parse_overlay_allowlist(text: &str) -> Vec<(String, String)> {
    text.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .filter_map(|line| {
            let (bundle, name) = line.split_once(':')?;
            (!bundle.is_empty() && !name.is_empty()).then(|| (bundle.to_owned(), name.to_owned()))
        })
        .collect()
}

fn overlay_allowlist() -> Vec<(String, String)> {
    if let Some(env) = std::env::var_os("DESKDIVE_OVERLAY_ALLOWLIST") {
        return parse_overlay_allowlist(&env.to_string_lossy());
    }
    std::env::var_os("HOME")
        .and_then(|home| {
            std::fs::read_to_string(
                std::path::Path::new(&home).join(".config/deskdive/overlay-allowlist.txt"),
            )
            .ok()
        })
        .map(|text| parse_overlay_allowlist(&text))
        .unwrap_or_default()
}

fn covers_display(rect: CGRect, display: CGRect) -> bool {
    const TOLERANCE: f64 = 2.0;
    (rect.origin.x - display.origin.x).abs() <= TOLERANCE
        && (rect.origin.y - display.origin.y).abs() <= TOLERANCE
        && (rect.size.width - display.size.width).abs() <= TOLERANCE
        && (rect.size.height - display.size.height).abs() <= TOLERANCE
}

// Pure decision: skip only when pid/id are valid, the exact (bundle, name)
// pair is allowlisted, and the window matches a display's full point bounds.
fn overlay_skippable(
    allowlist: &[(String, String)],
    bundle: Option<&str>,
    name: Option<&str>,
    pid: i32,
    id: u32,
    rect: CGRect,
    displays: &[CGRect],
) -> bool {
    if allowlist.is_empty() || pid <= 0 || id == 0 {
        return false;
    }
    let (Some(bundle), Some(name)) = (bundle, name) else {
        return false;
    };
    if bundle.is_empty() || name.is_empty() {
        return false;
    }
    allowlist.iter().any(|(b, n)| b == bundle && n == name)
        && displays.iter().any(|d| covers_display(rect, *d))
}

fn allowlisted_overlay(dict: CFRef, screens: &[Screen], pid: i32, id: u32) -> bool {
    let allowlist = overlay_allowlist();
    if allowlist.is_empty() || pid <= 0 || id == 0 {
        return false;
    }
    let Some(rect) = window_rect(dict) else {
        return false;
    };
    let name = unsafe {
        let text = msg!(
            CFDictionaryGetValue(dict, window::kCGWindowName.cast()),
            c"UTF8String",
            *const c_char
        );
        (!text.is_null())
            .then(|| CStr::from_ptr(text).to_str().ok())
            .flatten()
    };
    let bundle = bundle_id(pid);
    let displays: Vec<CGRect> = screens.iter().map(|s| s.points).collect();
    overlay_skippable(
        &allowlist,
        bundle.as_deref(),
        name,
        pid,
        id,
        rect,
        &displays,
    )
}

// Ordinary capture samples Quartz ordering only. NSWorkspace may be stale on a
// capture worker, and AXFocusedApplication can hang even with a messaging timeout.
// AX focus checks run on the independent entry worker. Recording separately polls
// Secure Event Input and AXSecureTextField in protected::is_protected_input_active.
pub(super) fn active_window(
    screens: &[Screen],
    apps: &[String],
) -> Option<(WindowInfo, WindowIdentity)> {
    front_window(screens, apps, None, true)
}

/// Find the frontmost visible standard (`layer == 0`) window matching `app_query`
/// (exact case-insensitive owner name first, then substring match) and return
/// `(owner_name, backing_pixel_bounds)`. Used by window-level attention outlines.
pub(crate) fn find_window_bounds_by_app(app_query: &str) -> Option<(String, Rect)> {
    let needle = app_query.trim();
    if needle.is_empty() {
        return None;
    }
    let displays = screens().ok()?;
    let _pool = Pool::new();
    let list = window::copy_window_info(
        window::kCGWindowListOptionOnScreenOnly | window::kCGWindowListExcludeDesktopElements,
        0,
    )?;
    let mut partial_match: Option<(String, Rect)> = None;
    let needle_lower = needle.to_ascii_lowercase();
    for dict in &list {
        unsafe {
            let value = |key| CFDictionaryGetValue(*dict, key);
            let layer = value(window::kCGWindowLayer.cast());
            if layer.is_null() || msg!(layer, c"intValue", i32) != 0 {
                continue;
            }
            let pid = msg!(value(window::kCGWindowOwnerPID.cast()), c"intValue", i32);
            if pid <= 0 || is_resident_hud_pid(pid) || pid as u32 == std::process::id() {
                continue;
            }
            let owner_ptr = msg!(
                value(window::kCGWindowOwnerName.cast()),
                c"UTF8String",
                *const c_char
            );
            if owner_ptr.is_null() {
                continue;
            }
            let owner = CStr::from_ptr(owner_ptr).to_string_lossy().into_owned();
            let Some(rect) = window_rect(*dict) else {
                continue;
            };
            if rect.size.width < 20.0 || rect.size.height < 20.0 {
                continue;
            }
            let Some(bounds) = pixel_bounds(&displays, rect) else {
                continue;
            };
            if bounds.width < 20 || bounds.height < 20 {
                continue;
            }
            if owner.eq_ignore_ascii_case(needle) {
                return Some((owner, bounds));
            }
            if partial_match.is_none() && owner.to_ascii_lowercase().contains(&needle_lower) {
                partial_match = Some((owner, bounds));
            }
        }
    }
    partial_match
}

/// Auth, security, and lock-screen system UI bundles that must never be treated as
/// interactive elevated launchers in `front_window`.
const ELEVATED_SECURITY_BUNDLES: &[&str] = &[
    "com.apple.SecurityAgent",
    "com.apple.LocalAuthentication.UIAgent",
    "com.apple.AuthKitUI",
    "com.apple.authorizationhost",
    "com.apple.loginwindow",
    "com.apple.keychainaccess",
    "com.apple.CoreServicesUIAgent",
    "com.apple.UserNotificationCenter",
];

fn is_elevated_security_bundle(bundle: Option<&str>) -> bool {
    bundle.is_some_and(|b| {
        ELEVATED_SECURITY_BUNDLES
            .iter()
            .any(|denied| denied.eq_ignore_ascii_case(b))
    })
}

/// Bounded-timeout Accessibility hit-test at global point `p` (logical display points).
/// Returns the owning PID that macOS actually routes clicks to at `p`, or `None` on
/// error/timeout so callers fail closed.
fn ax_hit_pid_at(p: CGPoint) -> Option<i32> {
    #[link(name = "ApplicationServices", kind = "framework")]
    unsafe extern "C" {
        fn AXIsProcessTrusted() -> u8;
        fn AXUIElementCreateSystemWide() -> CFRef;
        fn AXUIElementSetMessagingTimeout(element: CFRef, timeout: f32) -> i32;
        fn AXUIElementCopyElementAtPosition(
            application: CFRef,
            x: f32,
            y: f32,
            element: *mut CFRef,
        ) -> i32;
        fn AXUIElementGetPid(element: CFRef, pid: *mut i32) -> i32;
    }
    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFRelease(value: CFRef);
    }
    struct AxRef(CFRef);
    impl Drop for AxRef {
        fn drop(&mut self) {
            unsafe { CFRelease(self.0) };
        }
    }
    unsafe {
        if AXIsProcessTrusted() == 0 {
            return None;
        }
        let sys = AXUIElementCreateSystemWide();
        if sys.is_null() {
            return None;
        }
        let sys = AxRef(sys);
        let _ = AXUIElementSetMessagingTimeout(sys.0, 0.12);
        let mut hit: CFRef = std::ptr::null();
        if AXUIElementCopyElementAtPosition(sys.0, p.x as f32, p.y as f32, &mut hit) != 0
            || hit.is_null()
        {
            return None;
        }
        let hit = AxRef(hit);
        let mut pid: i32 = 0;
        if AXUIElementGetPid(hit.0, &mut pid) != 0 || pid <= 0 {
            return None;
        }
        Some(pid)
    }
}

/// Live Accessibility query for the currently focused application's PID.
/// Unlike `NSWorkspace.sharedWorkspace.frontmostApplication`, this is never stale on
/// Tokio worker threads or in processes without an active AppKit window loop.
fn ax_focused_app_pid() -> Option<i32> {
    #[link(name = "ApplicationServices", kind = "framework")]
    unsafe extern "C" {
        fn AXIsProcessTrusted() -> u8;
        fn AXUIElementCreateSystemWide() -> CFRef;
        fn AXUIElementSetMessagingTimeout(element: CFRef, timeout: f32) -> i32;
        fn AXUIElementCopyAttributeValue(element: CFRef, key: CFRef, value: *mut CFRef) -> i32;
        fn AXUIElementGetPid(element: CFRef, pid: *mut i32) -> i32;
    }
    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFRelease(value: CFRef);
        fn CFStringCreateWithCString(
            allocator: CFRef,
            bytes: *const c_char,
            encoding: u32,
        ) -> CFRef;
    }
    struct AxRef(CFRef);
    impl Drop for AxRef {
        fn drop(&mut self) {
            unsafe { CFRelease(self.0) };
        }
    }
    const UTF8: u32 = 0x08000100;
    const NO_VALUE: i32 = -25212;
    unsafe {
        if AXIsProcessTrusted() == 0 {
            return None;
        }
        let sys = AXUIElementCreateSystemWide();
        if sys.is_null() {
            return None;
        }
        let sys = AxRef(sys);
        let _ = AXUIElementSetMessagingTimeout(sys.0, 0.12);
        let key =
            CFStringCreateWithCString(std::ptr::null(), c"AXFocusedApplication".as_ptr(), UTF8);
        if key.is_null() {
            return None;
        }
        let key = AxRef(key);
        let mut val: CFRef = std::ptr::null();
        let status = AXUIElementCopyAttributeValue(sys.0, key.0, &mut val);
        if (status != 0 && status != NO_VALUE) || val.is_null() {
            return None;
        }
        let app = AxRef(val);
        let mut pid: i32 = 0;
        if AXUIElementGetPid(app.0, &mut pid) != 0 || pid <= 0 {
            return None;
        }
        Some(pid)
    }
}

/// If a non-activating elevated launcher (such as Spotlight / Siri AI / Raycast) currently
/// holds macOS Accessibility focus in unpinned mode, return its `(pid, focused_window_rect)`.
fn ax_focused_elevated_window(top_layer0_pid: Option<i32>) -> Option<(i32, CGRect)> {
    if crate::control::pin::is_pinned() {
        return None;
    }
    #[link(name = "ApplicationServices", kind = "framework")]
    unsafe extern "C" {
        fn AXIsProcessTrusted() -> u8;
        fn AXUIElementCreateSystemWide() -> CFRef;
        fn AXUIElementSetMessagingTimeout(element: CFRef, timeout: f32) -> i32;
        fn AXUIElementCopyAttributeValue(element: CFRef, key: CFRef, value: *mut CFRef) -> i32;
        fn AXUIElementGetPid(element: CFRef, pid: *mut i32) -> i32;
        fn AXValueGetTypeID() -> usize;
        fn AXValueGetValue(value: CFRef, kind: u32, out: *mut c_void) -> u8;
    }
    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFRelease(value: CFRef);
        fn CFGetTypeID(value: CFRef) -> usize;
        fn CFStringCreateWithCString(
            allocator: CFRef,
            bytes: *const c_char,
            encoding: u32,
        ) -> CFRef;
    }
    struct AxRef(CFRef);
    impl Drop for AxRef {
        fn drop(&mut self) {
            unsafe { CFRelease(self.0) };
        }
    }
    const UTF8: u32 = 0x08000100;
    const NO_VALUE: i32 = -25212;
    let copy_attr = |el: CFRef, name: &CStr| -> Option<AxRef> {
        unsafe {
            let key = CFStringCreateWithCString(std::ptr::null(), name.as_ptr(), UTF8);
            if key.is_null() {
                return None;
            }
            let key = AxRef(key);
            let mut val: CFRef = std::ptr::null();
            let status = AXUIElementCopyAttributeValue(el, key.0, &mut val);
            if (status == 0 || status == NO_VALUE) && !val.is_null() {
                Some(AxRef(val))
            } else {
                None
            }
        }
    };
    unsafe {
        if AXIsProcessTrusted() == 0 {
            return None;
        }
        let sys = AXUIElementCreateSystemWide();
        if sys.is_null() {
            return None;
        }
        let sys = AxRef(sys);
        let _ = AXUIElementSetMessagingTimeout(sys.0, 0.12);
        let app = copy_attr(sys.0, c"AXFocusedApplication")?;
        let mut pid: i32 = 0;
        if AXUIElementGetPid(app.0, &mut pid) != 0 || pid <= 0 {
            return None;
        }
        if top_layer0_pid == Some(pid) {
            return None;
        }
        if is_elevated_security_bundle(bundle_id(pid).as_deref()) {
            return None;
        }
        let _ = AXUIElementSetMessagingTimeout(app.0, 0.12);
        let win = copy_attr(app.0, c"AXFocusedWindow")?;
        let mut win_pid: i32 = 0;
        if AXUIElementGetPid(win.0, &mut win_pid) != 0 || win_pid != pid {
            return None;
        }
        let pos = copy_attr(win.0, c"AXPosition")?;
        let size = copy_attr(win.0, c"AXSize")?;
        let mut frame = CGRect::default();
        if CFGetTypeID(pos.0) != AXValueGetTypeID()
            || CFGetTypeID(size.0) != AXValueGetTypeID()
            || AXValueGetValue(pos.0, 1, (&raw mut frame.origin).cast()) == 0
            || AXValueGetValue(size.0, 2, (&raw mut frame.size).cast()) == 0
            || frame.is_empty()
        {
            return None;
        }
        Some((pid, frame))
    }
}

/// Per-PID check for whether an elevated non-security launcher (e.g. Spotlight,
/// Raycast) currently holds AX focus. Works on macOS 27 headless worker threads
/// even when system-wide `AXFocusedApplication` returns `-25204`.
fn ax_pid_has_focus(pid: i32) -> bool {
    #[link(name = "ApplicationServices", kind = "framework")]
    unsafe extern "C" {
        fn AXIsProcessTrusted() -> u8;
        fn AXUIElementCreateApplication(pid: i32) -> CFRef;
        fn AXUIElementSetMessagingTimeout(element: CFRef, timeout: f32) -> i32;
        fn AXUIElementCopyAttributeValue(
            element: CFRef,
            attribute: CFRef,
            value: *mut CFRef,
        ) -> i32;
    }
    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFRelease(value: CFRef);
        fn CFStringCreateWithCString(alloc: CFRef, c_str: *const c_char, encoding: u32) -> CFRef;
    }
    struct AxRef(CFRef);
    impl Drop for AxRef {
        fn drop(&mut self) {
            unsafe { CFRelease(self.0) };
        }
    }
    const UTF8: u32 = 0x08000100;
    unsafe {
        if AXIsProcessTrusted() == 0 || pid <= 0 {
            return false;
        }
        let app = AXUIElementCreateApplication(pid);
        if app.is_null() {
            return false;
        }
        let app = AxRef(app);
        let _ = AXUIElementSetMessagingTimeout(app.0, 0.08);
        for attr in [c"AXFocusedUIElement", c"AXFocusedWindow"] {
            let key = CFStringCreateWithCString(std::ptr::null(), attr.as_ptr(), UTF8);
            if key.is_null() {
                continue;
            }
            let key = AxRef(key);
            let mut val: CFRef = std::ptr::null();
            let status = AXUIElementCopyAttributeValue(app.0, key.0, &mut val);
            if status == 0 && !val.is_null() {
                let _val = AxRef(val);
                return true;
            }
        }
        false
    }
}

/// Pure selection rule for `frontmost_app_pid_fallback`:
/// scans live Quartz z-order front-to-back, preferring a focused elevated launcher
/// (`0 < layer < 24`, non-security, AX-focused) above standard windows, and otherwise
/// selecting the frontmost `layer == 0` window's PID (skipping self and resident HUD).
fn select_live_frontmost_pid(
    entries: &[(i32, i32, f64, f64, bool, bool)],
    self_pid: i32,
    resident_hud_pid: Option<u32>,
) -> Option<i32> {
    for &(layer, pid, width, height, is_security, has_focused_ax) in entries {
        if pid <= 0
            || pid == self_pid
            || resident_hud_pid.is_some_and(|r| r == pid as u32)
            || width < 20.0
            || height < 20.0
        {
            continue;
        }
        if layer > 0 && layer < 24 && !is_security && has_focused_ax {
            return Some(pid);
        }
        if layer == 0 {
            return Some(pid);
        }
    }
    None
}

/// Live fallback PID for macOS 27 worker threads where system-wide
/// `AXFocusedApplication` returns `kAXErrorCannotComplete` (-25204).
///
/// Queries WindowServer directly via `CGWindowListCopyWindowInfo` instead of
/// `NSWorkspace.sharedWorkspace.frontmostApplication`, which caches per-runloop
/// and stays frozen at the startup app inside headless stdio MCP processes.
pub(super) fn frontmost_app_pid_fallback() -> Option<i32> {
    let _pool = Pool::new();
    let self_pid = std::process::id() as i32;
    let resident_hud_pid = RESIDENT_HUD_CANVAS
        .lock()
        .ok()
        .and_then(|s| s.map(|(p, _)| p));
    let list = window::copy_window_info(
        window::kCGWindowListOptionOnScreenOnly | window::kCGWindowListExcludeDesktopElements,
        0,
    )?;
    let mut checked_elevated = Vec::new();
    let mut entries = Vec::new();
    for dict in &list {
        let layer = unsafe {
            msg!(
                CFDictionaryGetValue(*dict, window::kCGWindowLayer.cast()),
                c"intValue",
                i32
            )
        };
        if layer < 0 || layer >= 24 {
            continue;
        }
        let pid = unsafe {
            msg!(
                CFDictionaryGetValue(*dict, window::kCGWindowOwnerPID.cast()),
                c"intValue",
                i32
            )
        };
        if pid <= 0 || pid == self_pid || resident_hud_pid.is_some_and(|r| r == pid as u32) {
            continue;
        }
        let Some(rect) = window_rect(*dict) else {
            continue;
        };
        if rect.size.width < 20.0 || rect.size.height < 20.0 {
            continue;
        }
        if layer == 0 {
            entries.push((layer, pid, rect.size.width, rect.size.height, false, false));
            break;
        }
        let is_security = is_elevated_security_bundle(bundle_id(pid).as_deref());
        let has_focus = if !is_security && !checked_elevated.contains(&pid) {
            checked_elevated.push(pid);
            ax_pid_has_focus(pid)
        } else {
            false
        };
        entries.push((
            layer,
            pid,
            rect.size.width,
            rect.size.height,
            is_security,
            has_focus,
        ));
    }
    select_live_frontmost_pid(&entries, self_pid, resident_hud_pid)
}

// Quartz returns front-to-back dictionaries. For an effect edge, every window
// above the foreground that covers the actual anchor is a potential occluder.
pub(super) fn front_window(
    screens: &[Screen],
    apps: &[String],
    anchor: Option<CGPoint>,
    capture: bool,
) -> Option<(WindowInfo, WindowIdentity)> {
    unsafe extern "C" {
        fn CGRectEqualToRect(a: CGRect, b: CGRect) -> bool;
    }
    let rects_overlap = |a: CGRect, b: CGRect| -> bool {
        a.size.width > 0.0
            && a.size.height > 0.0
            && b.size.width > 0.0
            && b.size.height > 0.0
            && a.origin.x < b.origin.x + b.size.width
            && b.origin.x < a.origin.x + a.size.width
            && a.origin.y < b.origin.y + b.size.height
            && b.origin.y < a.origin.y + a.size.height
    };
    let _pool = Pool::new();
    let list = window::copy_window_info(
        window::kCGWindowListOptionOnScreenOnly | window::kCGWindowListExcludeDesktopElements,
        0,
    )?;
    let top_layer0_pid = list.iter().find_map(|dict| unsafe {
        let value = |key| CFDictionaryGetValue(*dict, key);
        let layer = value(window::kCGWindowLayer.cast());
        if !layer.is_null() && msg!(layer, c"intValue", i32) == 0 {
            let pid = msg!(value(window::kCGWindowOwnerPID.cast()), c"intValue", i32);
            (pid > 0).then_some(pid)
        } else {
            None
        }
    });
    let mut cached_elevated_focus: Option<Option<(i32, CGRect)>> = None;
    let mut elevated_focus = || -> Option<(i32, CGRect)> {
        *cached_elevated_focus.get_or_insert_with(|| ax_focused_elevated_window(top_layer0_pid))
    };
    let mut cached_ax_hit: Option<Option<i32>> = None;
    let mut ax_hit =
        |p: CGPoint| -> Option<i32> { *cached_ax_hit.get_or_insert_with(|| ax_hit_pid_at(p)) };
    for dict in &list {
        unsafe {
            let value = |key| CFDictionaryGetValue(*dict, key);
            let layer = value(window::kCGWindowLayer.cast());
            if layer.is_null() {
                return None;
            }
            let layer_num = msg!(layer, c"intValue", i32);
            if layer_num != 0 {
                let id = msg!(
                    value(window::kCGWindowNumber.cast()),
                    c"unsignedIntValue",
                    u32
                );
                let pid = msg!(value(window::kCGWindowOwnerPID.cast()), c"intValue", i32);
                let own_canvas = id != 0
                    && pid > 0
                    && pid as u32 == std::process::id()
                    && HUD
                        .lock()
                        .ok()
                        .and_then(|h| h.snapshot())
                        .is_some_and(|(ids, _)| ids[0] == id);
                let resident_canvas = is_resident_hud_canvas(pid, id);
                if let Some(p) = anchor {
                    if let Some(rect) = window_rect(*dict)
                        && rect.contains(&p)
                    {
                        if own_canvas
                            || resident_canvas
                            || allowlisted_overlay(*dict, screens, pid, id)
                        {
                            continue;
                        }
                        // Real AX hit-test tie-breaker: if macOS routes clicks at `p` to a
                        // different process underneath (e.g. transparent regions of Notification
                        // Center, Sand, or Siri AI), skip this click-through overlay.
                        let Some(hit_pid) = ax_hit(p) else {
                            return None;
                        };
                        if hit_pid != pid {
                            continue;
                        }
                        // If macOS routes clicks at `p` to this elevated window AND it is the
                        // active non-activating launcher (e.g. Spotlight / Siri AI / Raycast),
                        // return it as the hit target.
                        if layer_num > 0
                            && layer_num < 24
                            && pid > 0
                            && id != 0
                            && let Some((ax_pid, ax_frame)) = elevated_focus()
                            && ax_pid == pid
                            && (CGRectEqualToRect(rect, ax_frame) || rects_overlap(rect, ax_frame))
                        {
                            let string = |key| {
                                let text = msg!(value(key), c"UTF8String", *const c_char);
                                (!text.is_null())
                                    .then(|| CStr::from_ptr(text).to_string_lossy().into_owned())
                            };
                            let app = if apps.is_empty() {
                                string(window::kCGWindowOwnerName.cast())
                            } else {
                                Some(bundle_id(pid)?)
                            };
                            if semantic::app_excluded(apps, || app.as_deref()) {
                                return None;
                            }
                            let info = WindowInfo {
                                editable: None,
                                id: id.to_string(),
                                title: if capture {
                                    string(window::kCGWindowName.cast()).unwrap_or_default()
                                } else {
                                    String::new()
                                },
                                app,
                                bounds: pixel_bounds(screens, rect),
                            };
                            let identity = WindowIdentity {
                                process_id: Some(pid as u32),
                                ..WindowIdentity::from(&info)
                            };
                            return Some((info, identity));
                        }
                        return None;
                    }
                } else if layer_num > 0
                    && layer_num < 24
                    && pid > 0
                    && id != 0
                    && !own_canvas
                    && !resident_canvas
                    && let Some(rect) = window_rect(*dict)
                    && let Some((ax_pid, ax_frame)) = elevated_focus()
                    && ax_pid == pid
                    && (CGRectEqualToRect(rect, ax_frame) || rects_overlap(rect, ax_frame))
                {
                    let string = |key| {
                        let text = msg!(value(key), c"UTF8String", *const c_char);
                        (!text.is_null())
                            .then(|| CStr::from_ptr(text).to_string_lossy().into_owned())
                    };
                    let app = if apps.is_empty() {
                        string(window::kCGWindowOwnerName.cast())
                    } else {
                        Some(bundle_id(pid)?)
                    };
                    if semantic::app_excluded(apps, || app.as_deref()) {
                        return None;
                    }
                    let info = WindowInfo {
                        editable: None,
                        id: id.to_string(),
                        title: if capture {
                            string(window::kCGWindowName.cast()).unwrap_or_default()
                        } else {
                            String::new()
                        },
                        app,
                        bounds: pixel_bounds(screens, rect),
                    };
                    let identity = WindowIdentity {
                        process_id: Some(pid as u32),
                        ..WindowIdentity::from(&info)
                    };
                    return Some((info, identity));
                }
                continue;
            }
            let pid = msg!(value(window::kCGWindowOwnerPID.cast()), c"intValue", i32);
            let id = msg!(
                value(window::kCGWindowNumber.cast()),
                c"unsignedIntValue",
                u32
            );
            if pid <= 0 || id == 0 {
                return None;
            }
            let rect = window_rect(*dict)?;
            if !capture {
                if let Some(p) = anchor {
                    // For pointer actions, skip layer-0 windows that do not cover the
                    // target point so clicks/scrolls on visible non-frontmost windows
                    // or main windows beneath smaller auxiliary windows still resolve.
                    if !rect.contains(&p) {
                        continue;
                    }
                } else {
                    // Use live AXFocusedApplication PID when it actually owns an on-screen
                    // layer-0 window; otherwise (e.g. windowless Siri AI left in AX focus
                    // after Spotlight dismisses on macOS 27) fall back to WindowServer's
                    // live top layer-0 PID.
                    let front_pid = ax_focused_app_pid()
                        .filter(|&fp| {
                            list.iter().any(|d| {
                                let l = CFDictionaryGetValue(*d, window::kCGWindowLayer.cast());
                                !l.is_null()
                                    && msg!(l, c"intValue", i32) == 0
                                    && msg!(
                                        CFDictionaryGetValue(*d, window::kCGWindowOwnerPID.cast()),
                                        c"intValue",
                                        i32
                                    ) == fp
                            })
                        })
                        .or(top_layer0_pid)
                        .unwrap_or(pid);
                    if front_pid != pid {
                        return None;
                    }
                }
            }
            let string = |key| {
                let text = msg!(value(key), c"UTF8String", *const c_char);
                (!text.is_null()).then(|| CStr::from_ptr(text).to_string_lossy().into_owned())
            };
            let app = if apps.is_empty() {
                string(window::kCGWindowOwnerName.cast())
            } else {
                Some(bundle_id(pid)?)
            };
            if semantic::app_excluded(apps, || app.as_deref()) {
                return None;
            }
            let info = WindowInfo {
                editable: None,
                id: id.to_string(),
                title: if capture {
                    string(window::kCGWindowName.cast()).unwrap_or_default()
                } else {
                    String::new()
                },
                app,
                bounds: pixel_bounds(screens, rect),
            };
            let identity = WindowIdentity {
                process_id: Some(pid as u32),
                ..WindowIdentity::from(&info)
            };
            return Some((info, identity));
        }
    }
    None
}

pub(super) fn preflight(driver: &MacDesktop, target: &TargetBinding) -> CheckResult {
    let Ok(displays) = screens() else {
        return CheckResult::Unavailable;
    };
    let Some(pin) = driver
        .core
        .metadata()
        .into_iter()
        .find(|m| m.observation_id == target.observation.observation_id.get())
    else {
        return CheckResult::Unavailable;
    };
    if !displays.iter().map(Screen::info).eq(pin.monitors) {
        return CheckResult::Changed;
    }
    let point = match target.anchor {
        Some((x, y)) => {
            let Some(display) = displays.iter().find(|s| s.pixels.contains(x, y)) else {
                return CheckResult::Changed;
            };
            Some(display.to_point(x, y))
        }
        None => None,
    };
    let Some((window, foreground)) = front_window(&displays, driver.exclusions(), None, false)
    else {
        return CheckResult::Unavailable;
    };
    let hit = match point {
        Some(p) => match front_window(&displays, driver.exclusions(), Some(p), false) {
            Some((_, identity)) => Some(identity),
            None => return CheckResult::Unavailable,
        },
        None => None,
    };
    let binding = driver.binding();
    let live = SurfaceEvidence {
        binding: binding.reference,
        topology_revision: target.evidence.topology_revision,
        layout_revision: target.evidence.layout_revision,
        source_revision: driver.source_revision(pin.observation_id),
        foreground: Some(foreground),
        geometry: window.bounds.map(|outer_bounds| WindowGeometry {
            outer_bounds,
            visible_frame_bounds: None,
        }),
        hit,
    };
    let sampled = target.anchor.map(|anchor| viewport::ResolvedPoint {
        anchor,
        region: None,
    });
    target.check(binding.kind, None, &live, sampled.as_ref())
}

#[cfg(test)]
#[derive(Clone, Copy, Debug)]
struct MockWin {
    layer: i32,
    pid: i32,
    id: u32,
    rect: CGRect,
}

#[cfg(test)]
fn select_window_for_test(
    windows: &[MockWin],
    frontmost_pid: i32,
    self_pid: u32,
    self_canvas_id: u32,
    resident_canvas: Option<(u32, u32)>,
    anchor: Option<CGPoint>,
) -> Option<u32> {
    for w in windows {
        if w.layer != 0 {
            if let Some(p) = anchor
                && w.rect.contains(&p)
            {
                let own_canvas = w.id != 0 && w.pid as u32 == self_pid && self_canvas_id == w.id;
                let resident =
                    w.pid > 0 && w.id != 0 && resident_canvas == Some((w.pid as u32, w.id));
                if !own_canvas && !resident {
                    return None;
                }
            }
            continue;
        }
        if w.pid <= 0 || w.id == 0 {
            return None;
        }
        if let Some(p) = anchor {
            if !w.rect.contains(&p) {
                continue;
            }
            return Some(w.id);
        } else {
            if w.pid != frontmost_pid {
                return None;
            }
            return Some(w.id);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overlay_allowlist_skips_only_exact_full_display_overlays() {
        let rect = |x, y, w, h| CGRect::new(&CGPoint::new(x, y), &CGSize::new(w, h));
        let display = rect(0., 0., 1800., 1169.);
        let displays = [display];
        let grok = "com.anysphere.sand";
        let list = parse_overlay_allowlist(
            "# comment\n\ncom.anysphere.sand:Sand\nbroken\n:Sand\ncom.x:\n",
        );
        assert_eq!(list, vec![(grok.to_string(), "Sand".to_string())]);
        let check = |list: &[(String, String)], bundle, name, pid, id, r| {
            overlay_skippable(list, bundle, name, pid, id, r, &displays)
        };
        // Matching overlay covering the full display is skipped.
        assert!(check(&list, Some(grok), Some("Sand"), 43520, 6033, display));
        assert!(check(
            &list,
            Some(grok),
            Some("Sand"),
            43520,
            6034,
            rect(1., -1., 1799., 1170.5)
        ));
        // Visible bottom-right nugget and popups still block.
        assert!(!check(
            &list,
            Some(grok),
            Some("Sand"),
            43520,
            6031,
            rect(1354., 1037., 442., 176.)
        ));
        assert!(!check(
            &list,
            Some(grok),
            Some("Sand"),
            43520,
            6035,
            rect(660., 443., 480., 220.)
        ));
        assert!(!check(
            &list,
            Some(grok),
            Some("Sand"),
            43520,
            6032,
            rect(547., 316., 707., 474.)
        ));
        // Different bundle, different or missing title, case mismatch.
        assert!(!check(
            &list,
            Some("com.example.other"),
            Some("Sand"),
            1,
            2,
            display
        ));
        assert!(!check(&list, None, Some("Sand"), 1, 2, display));
        assert!(!check(
            &list,
            Some(grok),
            Some("Grok Bot"),
            43520,
            6029,
            display
        ));
        assert!(!check(&list, Some(grok), None, 43520, 6029, display));
        assert!(!check(
            &list,
            Some(grok),
            Some("sand"),
            43520,
            6033,
            display
        ));
        assert!(!check(
            &list,
            Some("com.anysphere.Sand"),
            Some("Sand"),
            43520,
            6033,
            display
        ));
        // Invalid pid/id.
        assert!(!check(&list, Some(grok), Some("Sand"), 0, 6033, display));
        assert!(!check(&list, Some(grok), Some("Sand"), 43520, 0, display));
        // Empty allowlist fails closed.
        assert!(!check(&[], Some(grok), Some("Sand"), 43520, 6033, display));
        assert!(parse_overlay_allowlist("").is_empty());
        // Partial display coverage (full width, not full height) blocks.
        assert!(!check(
            &list,
            Some(grok),
            Some("Sand"),
            43520,
            6033,
            rect(0., 0., 1800., 1100.)
        ));
    }

    #[test]
    fn coverage_uses_native_ids_for_every_intersecting_window() {
        use AppCoverage::*;
        let apps = ["com.example.Private".to_string()];
        let no_probe = || panic!("unnecessary bundle ID lookup");
        assert_eq!(window_coverage(&[], None, no_probe), Covered);
        assert_eq!(window_coverage(&apps, Some(false), no_probe), Covered);
        assert_eq!(window_coverage(&apps, None, no_probe), Uncertain);
        for id in [None, Some(" "), Some("")] {
            assert_eq!(
                window_coverage(&apps, Some(true), || id.map(str::to_owned)),
                Uncertain
            );
        }
        for (id, expected) in [
            ("com.example.private", Excluded),
            ("com.example.Private2", Covered),
        ] {
            assert_eq!(
                window_coverage(&apps, Some(true), || Some(id.into())),
                expected
            );
        }
    }

    #[test]
    #[ignore = "requires Accessibility and open Finder and TextEdit windows, changes focus"]
    fn capture_worker_tracks_frontmost_application_changes() {
        let displays = screens().unwrap();
        let mut previous = None;
        let mut first = None;
        for name in ["Finder", "TextEdit", "Finder"] {
            assert!(
                std::process::Command::new("open")
                    .args(["-a", name])
                    .status()
                    .unwrap()
                    .success()
            );
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
            let app = loop {
                std::thread::sleep(std::time::Duration::from_millis(100));
                if let Some(app) = active_window(&displays, &[]).and_then(|(w, _)| w.app)
                    && previous.as_ref() != Some(&app)
                {
                    break app;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "stale focus after {name}"
                );
            };
            first.get_or_insert_with(|| app.clone());
            previous = Some(app);
        }
        assert_eq!(previous, first);
    }

    const FIXTURE_BOUNDS: Rect = Rect {
        x: -2,
        y: -1,
        width: 6,
        height: 4,
    };

    fn fixture_screens() -> [Screen; 2] {
        let left = Rect {
            width: 3,
            height: 2,
            ..FIXTURE_BOUNDS
        };
        let right = Rect {
            x: 0,
            y: 0,
            width: 3,
            height: 3,
        };
        [(1, left), (2, right)].map(|(id, pixels)| Screen {
            id,
            pixels,
            points: CGRect::default(),
            scale: 1.,
            primary: id == 1,
        })
    }

    #[repr(C)]
    #[derive(Default)]
    struct CaptureStats {
        lookups: u32,
        starts: u32,
        excluded: [u32; 2],
        completed: u32,
        late: u32,
        failure: u32,
        wait_timed_out: u32,
        cached_displays: u32,
        newer_status: i64,
        newest_status: i64,
    }

    #[repr(u32)]
    #[derive(Clone, Copy, Debug)]
    enum Scenario {
        Success,
        LateImage,
        LateSignal,
        DisplayError,
        HidePanel,
        MissingPanel,
        LateContent,
        Concurrent,
        HidePanelDuringLookup,
        RetiredPanel,
        UnrequestedDisplay,
        StaleCacheLookup,
        PartialLookupTimeout,
        WarmTimeout,
        WarmReverseTimeout,
        WarmDisplayTimeout,
        OlderTimeoutAfterReuse,
        OlderTimeoutAfterPartialReuse,
        RestoreAfterEviction,
        RestorePartialAfterEviction,
        SkipRestoreAfterHudChange,
        SkipRestoreAfterReplacement,
        SkipStalePublication,
        MissingDisplay,
        SkipRestoreAfterNewerFailure,
        AtDeadline,
        SingleDisplay,
        PartialSubmissionTimeout,
        LookupError,
        MissingContent,
        ImageWithError,
    }

    #[link(name = "deskdive_capture_fixture", kind = "static")]
    unsafe extern "C" {
        fn dd_test_filter_orders_uses_by_batch() -> bool;
        fn dd_test_capture(
            screens: *mut Screenshot,
            images: *const *mut core_graphics::sys::CGImage,
            ids: *const u32,
            excluded_count: usize,
            scenario: Scenario,
            stats: *mut CaptureStats,
        ) -> i64;
    }

    fn fixture_capture(ids: [u32; 3], scenario: Scenario) -> (i64, CaptureStats, [Screenshot; 2]) {
        let tile = |screen: &Screen, red, blue| {
            let width = screen.pixels.width as usize;
            let height = screen.pixels.height as usize;
            let context = CGContext::create_bitmap_context(
                None,
                width,
                height,
                8,
                width * 4,
                &CGColorSpace::create_device_rgb(),
                kCGBitmapByteOrder32Big | kCGImageAlphaPremultipliedLast,
            );
            context.set_rgb_fill_color(red, 0., blue, 1.);
            context.fill_rect(CGRect::new(
                &CGPoint::default(),
                &CGSize::new(width as f64, height as f64),
            ));
            context.create_image().unwrap()
        };
        let displays = fixture_screens();
        let images = [tile(&displays[0], 1., 0.), tile(&displays[1], 0., 1.)];
        capture_images(ids, scenario, images)
    }

    fn capture_images(
        ids: [u32; 3],
        scenario: Scenario,
        images: [CGImage; 2],
    ) -> (i64, CaptureStats, [Screenshot; 2]) {
        let mut requests = fixture_screens().each_ref().map(Screenshot::new);
        let (ids, count) = active_ids(ids);
        let mut stats = CaptureStats::default();
        let status = unsafe {
            dd_test_capture(
                requests.as_mut_ptr(),
                images.each_ref().map(CGImage::as_ptr).as_ptr(),
                ids.as_ptr(),
                count,
                scenario,
                &mut stats,
            )
        };
        (status, stats, requests)
    }

    #[test]
    fn consecutive_batches_release_native_images_on_success_timeout_and_error() {
        use core_graphics::{base::kCGRenderingIntentDefault, data_provider::CGDataProvider};

        for (scenario, status, starts) in [
            (Scenario::Success, 0, 2),
            (Scenario::SingleDisplay, 0, 1),
            (Scenario::Concurrent, 0, 2),
            (Scenario::LateImage, 60, 2),
            (Scenario::DisplayError, 42, 2),
            (Scenario::ImageWithError, 42, 2),
            (Scenario::LateSignal, 0, 2),
        ] {
            // CGDataProvider releases its Arc when the last image reference is dropped.
            let pixels = Arc::new([0u8; 3 * 3 * 4]);
            let images = fixture_screens().map(|screen| {
                let width = screen.pixels.width as usize;
                CGImage::new(
                    width,
                    screen.pixels.height as usize,
                    8,
                    32,
                    width * 4,
                    &CGColorSpace::create_device_rgb(),
                    kCGBitmapByteOrder32Big | kCGImageAlphaPremultipliedLast,
                    &CGDataProvider::from_buffer(pixels.clone()),
                    false,
                    kCGRenderingIntentDefault,
                )
            });
            let (actual, stats, requests) = capture_images([0; 3], scenario, images);
            assert_eq!(actual, status);
            assert_eq!(
                (stats.lookups, stats.starts, stats.excluded),
                (1, starts, [0, 0])
            );
            assert_eq!(
                requests
                    .iter()
                    .filter(|request| request.image.is_some())
                    .count(),
                if status == 0 { starts as usize } else { 0 },
                "{scenario:?}"
            );
            drop(requests);
            assert_eq!(Arc::strong_count(&pixels), 1);
        }
    }

    #[test]
    fn capture_fixture_rejects_resized_display_without_stretching_pixels() {
        let (status, _, mut requests) = fixture_capture([1, 2, 0], Scenario::Success);
        assert_eq!(status, 0);
        let mut displays = fixture_screens();
        displays[0].pixels.width += 1;
        assert!(matches!(
            compose_screenshots(FIXTURE_BOUNDS, displays.iter(), &mut requests),
            Err(DesktopError::Backend(message)) if message.contains("display 1 changed size")
        ));
    }

    #[test]
    fn capture_fixture_preserves_pixels_and_excludes_both_hud_windows() {
        let expected = RgbaImage::from_fn(6, 4, |x, y| {
            image::Rgba(if (2..5).contains(&x) && y >= 1 {
                [0, 0, 255, 255]
            } else if x < 3 && y < 2 {
                [255, 0, 0, 255]
            } else {
                [0, 0, 0, 0]
            })
        });
        for scenario in [
            Scenario::Success,
            Scenario::LateSignal,
            Scenario::Concurrent,
        ] {
            let (status, stats, mut requests) = fixture_capture([1, 2, 0], scenario);
            assert_eq!(status, 0);
            assert_eq!((stats.lookups, stats.starts, stats.completed), (1, 2, 2));
            let delayed = u32::from(matches!(scenario, Scenario::LateSignal));
            assert_eq!(
                (stats.wait_timed_out, stats.late),
                (delayed, delayed),
                "{scenario:?}"
            );
            assert_eq!(stats.excluded, [0b011; 2]);
            let frame =
                compose_screenshots(FIXTURE_BOUNDS, fixture_screens().iter(), &mut requests)
                    .unwrap();
            assert_eq!(frame, expected);
        }
    }

    #[test]
    fn cached_filters_cover_ordered_out_panel_and_hidden_hud() {
        let (status, stats, _) = fixture_capture([1, 2, 3], Scenario::HidePanel);
        assert_eq!(status, 0);
        assert_eq!(
            (stats.lookups, stats.starts, stats.excluded),
            (1, 6, [7; 2])
        );
    }

    #[test]
    fn fresh_filters_find_a_panel_ordered_out_during_lookup() {
        let (status, stats, _) = fixture_capture([1, 2, 3], Scenario::HidePanelDuringLookup);
        assert_eq!(status, 0);
        assert_eq!(
            (stats.lookups, stats.starts, stats.excluded),
            (1, 2, [7; 2])
        );
    }

    #[test]
    fn a_partial_cache_miss_can_skip_a_retired_panel() {
        let (status, stats, _) = fixture_capture([1, 2, 3], Scenario::RetiredPanel);
        assert_eq!(status, 0);
        assert_eq!(
            (stats.lookups, stats.starts, stats.excluded),
            (2, 4, [7, 3])
        );
    }

    #[test]
    fn cache_misses_only_build_filters_for_requested_displays() {
        let (status, stats, _) = fixture_capture([1, 2, 0], Scenario::UnrequestedDisplay);
        assert_eq!(status, 0);
        assert_eq!((stats.lookups, stats.starts), (1, 2));
    }

    #[test]
    fn a_stale_lookup_keeps_newer_cached_filters() {
        let (status, stats, _) = fixture_capture([1, 2, 0], Scenario::StaleCacheLookup);
        assert_eq!(status, 0);
        assert_eq!((stats.lookups, stats.starts), (2, 6));
    }

    #[test]
    fn a_lookup_failure_preserves_unused_cached_filters() {
        for (scenario, expected) in [
            (Scenario::PartialLookupTimeout, 60),
            (Scenario::LookupError, 43),
            (Scenario::MissingContent, 5),
        ] {
            let (status, stats, requests) = fixture_capture([1, 2, 0], scenario);
            assert_eq!((status, stats.failure), (expected, 0), "{scenario:?}");
            assert_eq!(
                (stats.lookups, stats.starts, stats.cached_displays),
                (2, 2, 0b01),
                "{scenario:?}"
            );
            assert!(requests.iter().all(|request| request.image.is_none()));
        }
    }

    #[test]
    fn a_missing_display_on_a_partial_cache_hit_starts_no_capture() {
        const ENODEV: i64 = 19;
        let (status, stats, requests) = fixture_capture([1, 2, 0], Scenario::MissingDisplay);
        assert_eq!((status, stats.failure), (ENODEV, 2));
        assert_eq!(
            (stats.lookups, stats.starts, stats.cached_displays),
            (2, 2, 0b01)
        );
        assert!(requests.iter().all(|request| request.image.is_none()));
    }

    #[test]
    fn a_capture_timeout_evicts_only_the_pending_or_failed_display_filters() {
        for (scenario, failure, starts, cached) in [
            (Scenario::WarmTimeout, 0, 4, 0b01),
            (Scenario::WarmReverseTimeout, 0, 4, 0b10),
            (Scenario::WarmDisplayTimeout, 2, 4, 0b01),
            (Scenario::PartialSubmissionTimeout, 0, 3, 0b10),
        ] {
            let (status, stats, requests) = fixture_capture([1, 2, 0], scenario);
            assert_eq!((status, stats.failure), (60, failure), "{scenario:?}");
            assert_eq!((stats.lookups, stats.starts), (1, starts), "{scenario:?}");
            assert_eq!(stats.cached_displays, cached, "{scenario:?}");
            assert!(requests.iter().all(|request| request.image.is_none()));
        }
    }

    #[test]
    fn an_older_timeout_keeps_filters_used_successfully_by_a_newer_capture() {
        for (scenario, newer_status, cached) in [
            (Scenario::OlderTimeoutAfterReuse, 0, 0b11),
            (Scenario::OlderTimeoutAfterPartialReuse, 60, 0b01),
        ] {
            let (status, stats, requests) = fixture_capture([1, 2, 0], scenario);
            assert_eq!(status, 60, "{scenario:?}");
            assert_eq!(stats.newer_status, newer_status, "{scenario:?}");
            assert_eq!((stats.lookups, stats.starts), (1, 6), "{scenario:?}");
            assert_eq!(stats.cached_displays, cached, "{scenario:?}");
            assert!(requests.iter().all(|request| request.image.is_none()));
        }
    }

    #[test]
    fn a_newer_capture_restores_only_evicted_filters_that_still_cover_the_hud() {
        for (scenario, newer_status, lookups, starts, cached) in [
            (Scenario::RestoreAfterEviction, 0, 1, 6, 0b11),
            (Scenario::RestorePartialAfterEviction, 60, 1, 6, 0b01),
            (Scenario::SkipRestoreAfterHudChange, 0, 1, 6, 0b00),
            (Scenario::SkipRestoreAfterReplacement, 0, 2, 10, 0b01),
        ] {
            let (status, stats, requests) = fixture_capture([1, 2, 0], scenario);
            assert_eq!(status, 60, "{scenario:?}");
            assert_eq!(stats.newer_status, newer_status, "{scenario:?}");
            assert_eq!(
                (stats.lookups, stats.starts),
                (lookups, starts),
                "{scenario:?}"
            );
            assert_eq!(stats.cached_displays, cached, "{scenario:?}");
            assert!(requests.iter().all(|request| request.image.is_none()));
        }
    }

    #[test]
    fn late_callbacks_do_not_replace_newer_filter_outcomes() {
        assert!(unsafe { dd_test_filter_orders_uses_by_batch() });
    }

    #[test]
    fn a_middle_batch_cannot_restore_an_evicted_filter_after_a_newer_failure() {
        let (status, stats, requests) =
            fixture_capture([1, 2, 0], Scenario::SkipRestoreAfterNewerFailure);
        assert_eq!(status, 60);
        assert_eq!((stats.newer_status, stats.newest_status), (0, 42));
        assert_eq!(
            (stats.lookups, stats.starts, stats.cached_displays),
            (1, 8, 0b01)
        );
        assert!(requests.iter().all(|request| request.image.is_none()));
    }

    #[test]
    fn a_cold_capture_skips_cache_publication_after_the_hud_changes() {
        let (status, stats, _) = fixture_capture([1, 2, 0], Scenario::SkipStalePublication);
        assert_eq!(status, 0);
        assert_eq!(
            (stats.lookups, stats.starts, stats.cached_displays),
            (1, 2, 0)
        );
    }

    #[test]
    fn newly_visible_panel_requires_a_fresh_complete_filter() {
        let (status, stats, requests) = fixture_capture([1, 2, 0], Scenario::MissingPanel);
        assert_eq!(status, i64::MIN);
        assert_eq!((stats.lookups, stats.starts), (2, 2));
        assert!(requests.iter().all(|r| r.image.is_none()));
    }

    #[test]
    fn capture_fixture_rejects_incomplete_hud_exclusion_before_capturing() {
        for ids in [[1, u32::MAX, 0], [u32::MAX, 2, 0], [1, 2, u32::MAX]] {
            let (status, stats, requests) = fixture_capture(ids, Scenario::Success);
            assert_eq!(status, i64::MIN);
            assert_eq!((stats.lookups, stats.starts), (1, 0));
            assert!(requests.iter().all(|request| request.image.is_none()));
        }
    }

    #[test]
    fn capture_fixture_discards_partial_batches() {
        const ETIMEDOUT: i64 = 60;
        for (scenario, result, counts, wait_timed_out) in [
            (Scenario::LateImage, (ETIMEDOUT, 0), (2, 1, 1), 1),
            (Scenario::AtDeadline, (ETIMEDOUT, 0), (2, 2, 0), 0),
            (Scenario::DisplayError, (42, 2), (2, 2, 0), 0),
            (Scenario::LateContent, (ETIMEDOUT, 0), (0, 0, 1), 1),
        ] {
            let (status, stats, requests) = fixture_capture([1, 2, 0], scenario);
            assert_eq!((status, stats.failure), result, "{scenario:?}");
            assert_eq!(
                (stats.starts, stats.completed, stats.late),
                counts,
                "{scenario:?}"
            );
            assert_eq!(stats.wait_timed_out, wait_timed_out, "{scenario:?}");
            assert_eq!(stats.lookups, 1);
            assert!(requests.iter().all(|request| request.image.is_none()));
        }
    }

    #[test]
    #[ignore = "requires macOS 14+ and screen recording permission"]
    fn screen_capture_kit_consecutive_frames() {
        assert!(unsafe { dd_has_screenshots() });
        let displays = screens().unwrap();
        let bounds = displays[0].pixels;
        for _ in 0..8 {
            let started = std::time::Instant::now();
            let frame = capture(&displays, bounds).unwrap();
            assert_eq!(frame.dimensions(), (bounds.width, bounds.height));
            eprintln!("ScreenCaptureKit frame {:?}", started.elapsed());
        }
    }

    #[test]
    #[ignore = "requires macOS 14+, screen recording permission and a visible window"]
    fn screen_capture_kit_requires_complete_hud_exclusion() {
        assert!(unsafe { dd_has_screenshots() });
        let display = screens().unwrap()[0];
        let grab = |ids| screenshots(&mut [Screenshot::new(&display)], ids, 0);
        // Pick an ID that ScreenCaptureKit actually exposes. The Quartz
        // list can also include system windows that aren't shareable.
        let windows = window::create_window_list(window::kCGWindowListOptionOnScreenOnly, 0)
            .unwrap()
            .get_all_values();
        let visible = windows
            .into_iter()
            .map(|id| id as usize as u32)
            .filter(|&id| id != 0)
            .find(|&id| grab([id, 0, 0]).is_ok())
            .expect("a shareable window");
        grab([0, visible, 0]).unwrap();
        for ids in [
            [visible, u32::MAX, 0],
            [u32::MAX, visible, 0],
            [u32::MAX, u32::MAX - 1, 0],
        ] {
            assert!(matches!(grab(ids), Err(DesktopError::Backend(msg))
                if msg.contains("incomplete HUD window exclusion")));
        }
    }

    // Opt in on a Mac with two active displays and screen recording permission.
    // No pixels leave this process.
    #[test]
    #[ignore = "requires macOS 14+, screen recording permission and two displays"]
    fn screen_capture_kit_multiple_displays() {
        assert!(unsafe { dd_has_screenshots() });
        let displays = screens().unwrap();
        assert!(displays.len() >= 2);
        let mapper =
            crate::desktop::CoordinateMapper::new(displays.iter().map(Screen::info).collect())
                .unwrap();
        let desktop = mapper.bounds(None).unwrap();
        let combined = capture(&displays, desktop).unwrap();
        assert_eq!(combined.dimensions(), (desktop.width, desktop.height));
        for display in &displays {
            let b = display.pixels;
            let single = capture(&displays, b).unwrap();
            assert_eq!(single.dimensions(), (b.width, b.height));
            let offset = (b.x.abs_diff(desktop.x), b.y.abs_diff(desktop.y));
            // A transparent region means this screen was skipped in composition.
            for (frame, (x, y)) in [(&single, (0, 0)), (&combined, offset)] {
                assert_ne!(frame.get_pixel(x + b.width / 2, y + b.height / 2)[3], 0);
            }
        }
    }

    #[test]
    fn backing_pixel_edges_survive_mixed_scales_and_negative_origins() {
        let display = |x: f64, y: f64, scale: f64| Screen {
            id: 0,
            primary: x == 0. && y == 0.,
            scale,
            points: CGRect::new(&CGPoint::new(x, y), &CGSize::new(1440., 900.)),
            pixels: Rect {
                x: 0,
                y: 0,
                width: (1440. * scale) as u32,
                height: (900. * scale) as u32,
            },
        };
        let mut screens = [
            display(-1440., 0., 2.),
            display(0., 0., 2.),
            display(1440., 0., 1.),
            display(0., -900., 1.),
        ];
        layout(&mut screens, true);
        layout(&mut screens, false);
        for screen in screens {
            let b = screen.pixels;
            let origin = screen.points.origin;
            assert_eq!(b.x, (origin.x * 2.) as i32);
            assert_eq!(b.y, origin.y as i32);
            let last = (b.x + b.width as i32 - 1, b.y + b.height as i32 - 1);
            assert_eq!(screen.to_pixels(screen.to_point(last.0, last.1)), last);
        }
    }

    #[test]
    fn pointer_hit_skips_non_covering_layer0_and_resident_canvas_but_blocks_occluders() {
        let rect = |x, y, w, h| CGRect::new(&CGPoint::new(x, y), &CGSize::new(w, h));
        let full = rect(0., 0., 1800., 1169.);
        let claude_main = rect(0., 40., 900., 1000.);
        let claude_modal = rect(200., 120., 500., 300.);
        let terminal = rect(920., 40., 860., 1000.);
        let resident_pill = rect(1450., 20., 320., 44.);

        let windows = [
            MockWin {
                layer: 25,
                pid: 700,
                id: 7001,
                rect: full,
            },
            MockWin {
                layer: 25,
                pid: 700,
                id: 7002,
                rect: resident_pill,
            },
            MockWin {
                layer: 0,
                pid: 200,
                id: 2001,
                rect: terminal,
            },
            MockWin {
                layer: 0,
                pid: 100,
                id: 1002,
                rect: claude_modal,
            },
            MockWin {
                layer: 0,
                pid: 100,
                id: 1001,
                rect: claude_main,
            },
        ];

        assert_eq!(
            select_window_for_test(
                &windows,
                200,
                999,
                0,
                Some((700, 7001)),
                Some(CGPoint::new(100., 600.))
            ),
            Some(1001)
        );
        assert_eq!(
            select_window_for_test(
                &windows,
                100,
                999,
                0,
                Some((700, 7001)),
                Some(CGPoint::new(300., 200.))
            ),
            Some(1002)
        );
        assert_eq!(
            select_window_for_test(
                &windows,
                200,
                999,
                0,
                Some((700, 7001)),
                Some(CGPoint::new(1500., 35.))
            ),
            None
        );
        assert_eq!(
            select_window_for_test(&windows, 200, 999, 0, Some((700, 7001)), None),
            Some(2001)
        );
        assert_eq!(
            select_window_for_test(&windows, 100, 999, 0, Some((700, 7001)), None),
            None
        );
    }

    #[test]
    fn resident_hud_canvas_registration_matches_and_clears() {
        set_resident_hud_canvas(4242, 9001);
        assert!(is_resident_hud_canvas(4242, 9001));
        assert!(!is_resident_hud_canvas(4242, 9002));
        assert!(!is_resident_hud_canvas(4243, 9001));
        set_resident_hud_windows(4242, [9001, 9002, 9003]);
        assert!(is_resident_hud_canvas(4242, 9001));
        assert!(is_resident_hud_canvas(4242, 9002));
        assert!(is_resident_hud_canvas(4242, 9003));
        assert!(!is_resident_hud_canvas(4242, 9004));
        clear_resident_hud_canvas();
        assert!(!is_resident_hud_canvas(4242, 9001));
        assert!(!is_resident_hud_canvas(4242, 9002));
    }

    #[test]
    fn select_live_frontmost_pid_uses_live_z_order_and_focused_launchers() {
        // (layer, pid, width, height, is_security, has_focused_ax)
        let self_pid = 100;
        let hud_pid = Some(200);

        // 1. Live frontmost layer-0 window (Mail=51092) wins over background (Antigravity=22924),
        // skipping self, resident HUD, and unfocused overlays.
        let mail_front = vec![
            (20, 200, 1800.0, 1200.0, false, false),  // resident HUD
            (20, 900, 300.0, 80.0, false, false),     // unfocused notification/overlay
            (0, 51092, 1660.0, 1884.0, false, false), // Mail (live frontmost)
            (0, 22924, 3402.0, 1800.0, false, false), // Antigravity (behind)
        ];
        assert_eq!(
            select_live_frontmost_pid(&mail_front, self_pid, hud_pid),
            Some(51092)
        );

        // 2. Focused elevated Spotlight launcher (pid=777) above Mail wins over Mail.
        let spotlight_open = vec![
            (20, 777, 680.0, 68.0, false, true),      // Spotlight focused
            (0, 51092, 1660.0, 1884.0, false, false), // Mail behind
        ];
        assert_eq!(
            select_live_frontmost_pid(&spotlight_open, self_pid, hud_pid),
            Some(777)
        );

        // 3. Elevated security/TCC dialog (is_security=true) is never picked as a launcher.
        let tcc_dialog = vec![
            (20, 888, 320.0, 220.0, true, true), // TCC System Events dialog
            (0, 51092, 1660.0, 1884.0, false, false),
        ];
        assert_eq!(
            select_live_frontmost_pid(&tcc_dialog, self_pid, hud_pid),
            Some(51092)
        );
    }
}
