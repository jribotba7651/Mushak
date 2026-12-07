//! Native window chrome for the settings window.
//!
//! The design draws its own 46px title bar, but miniquad's `Conf` has no
//! borderless option on Windows — `get_win_style()` always sets `WS_CAPTION`
//! for a non-fullscreen window. It does expose the raw `HWND`, so we take the
//! window over after creation and restyle it ourselves.

use std::cell::Cell;
use std::time::{Duration, Instant};

use ply_engine::prelude::miniquad;
use windows::Win32::Foundation::{HWND, LPARAM, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MonitorFromRect, MonitorFromWindow, HMONITOR, MONITORINFO,
    MONITOR_DEFAULTTONEAREST,
};
use windows::Win32::UI::HiDpi::AdjustWindowRectExForDpi;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetDoubleClickTime, GetKeyState, ReleaseCapture, VK_LBUTTON,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetCursorPos, GetSystemMetrics, GetWindowLongPtrW, GetWindowRect, IsIconic, IsZoomed,
    PostMessageW, SetWindowLongPtrW, SetWindowPos, ShowWindow, GWL_STYLE, HTCAPTION,
    SET_WINDOW_POS_FLAGS, SM_CXDOUBLECLK, SM_CXDRAG, SM_CYDOUBLECLK, SM_CYDRAG, SWP_FRAMECHANGED,
    SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SW_MINIMIZE, SW_RESTORE, WINDOW_EX_STYLE,
    WINDOW_STYLE, WM_LBUTTONUP, WM_NCLBUTTONDOWN, WS_CLIPCHILDREN, WS_CLIPSIBLINGS, WS_MAXIMIZEBOX,
    WS_MINIMIZEBOX, WS_POPUP, WS_SIZEBOX, WS_SYSMENU, WS_VISIBLE,
};

// Maximise state lives in thread-locals rather than a `Mutex`. Everything here
// runs on the UI thread, and several of these functions call `SetWindowPos`,
// which sends `WM_SIZE`/`WM_WINDOWPOSCHANGED` synchronously into miniquad's
// window procedure — which, inside a modal size/move loop, runs a whole frame
// off `WM_TIMER`, and that frame asks `is_maximized()`. A `Mutex` held across
// such a call would deadlock on re-entry; a `Cell` is only ever read or written
// in one step, so re-entry can at worst see the value from before the call.
thread_local! {
    /// Where the window was before we filled the work area; `Some` while
    /// maximised by us.
    ///
    /// We maximise by hand instead of `ShowWindow(SW_MAXIMIZE)`: a `WS_POPUP`
    /// window has no caption, and Windows then sizes a maximised window to the
    /// whole monitor, covering the taskbar. Filling `rcWork` ourselves keeps
    /// the taskbar visible without subclassing miniquad's window procedure.
    ///
    /// Only our own button, double-click and drag go through this. Win+Up and
    /// Aero Snap to the top edge still use Windows' own maximise, which covers
    /// the taskbar exactly as it did before this existed; [`is_maximized`]
    /// reports that via `IsZoomed`. If the work area changes while we are
    /// maximised (taskbar moved or resized, monitor layout changed), the window
    /// no longer matches it and the maximised state is quietly dropped rather
    /// than re-fitted.
    static RESTORE_RECT: Cell<Option<RECT>> = const { Cell::new(None) };

    /// True while we are switching the window into or out of our maximise. A
    /// frame run from inside one of those Win32 calls would otherwise see the
    /// half-changed window, decide it no longer fills the work area and undo
    /// the change midway.
    static IN_TRANSITION: Cell<bool> = const { Cell::new(false) };

    /// When and where the title bar was last pressed, for double-click
    /// detection.
    static LAST_TITLEBAR_PRESS: Cell<Option<(Instant, POINT)>> = const { Cell::new(None) };

    /// Where a press on a maximised window's title bar began. The window is
    /// only restored once the pointer has moved past the drag threshold, so
    /// the first press of a double-click does not shrink it.
    static PENDING_DRAG: Cell<Option<POINT>> = const { Cell::new(None) };

    /// The window's outer rect the last time it was seen neither maximised nor
    /// minimised. Windows' own maximise (Win+Up, snap) keeps its restore rect
    /// to itself in workspace coordinates; this is what we save instead.
    static LAST_NORMAL_RECT: Cell<Option<RECT>> = const { Cell::new(None) };
}

/// The main window's HWND, or `None` before the window exists.
fn hwnd() -> Option<HWND> {
    let raw = miniquad::window::windows_hwnd();
    if raw.is_null() {
        return None;
    }
    Some(HWND(raw))
}

/// The resident publishes status even when no input arrives in Settings.
pub fn start_status_timer() {
    use windows::Win32::UI::WindowsAndMessaging::{IsIconic, SetTimer};

    unsafe extern "system" fn refresh(window: HWND, _message: u32, _id: usize, _time: u32) {
        if !unsafe { IsIconic(window) }.as_bool() {
            miniquad::window::schedule_update();
        }
    }
    // A window timer is removed when Windows destroys its owning HWND.
    let Some(window) = hwnd() else { return };
    if unsafe { SetTimer(window, 0x4d53, 1000, Some(refresh)) } == 0 {
        tracing::warn!("could not schedule device status refreshes in Settings");
    }
}

/// Strip the OS title bar and size the window to the design's dimensions,
/// keeping the resize border and the taskbar's minimise/restore animations
/// (which need `WS_MINIMIZEBOX`/`WS_MAXIMIZEBOX`).
///
/// `logical_w`/`logical_h` are design points. miniquad's `Conf` sizes the
/// window in *physical* pixels while `screen_width()` — what Ply lays out
/// against — reports *logical* points, so asking Conf for 968 yields a 484pt
/// canvas on a 200% display and the design overflows it. Scaling here, once the
/// window exists and `dpi_scale()` is known, is what keeps the two in step.
///
/// Safe to call more than once; call it after the first frame, once miniquad
/// has actually created the window.
pub fn make_frameless(logical_w: f32, logical_h: f32) {
    let Some(h) = hwnd() else {
        tracing::warn!("no HWND yet; window stays decorated");
        return;
    };
    let style = WS_POPUP
        | WS_VISIBLE
        | WS_SYSMENU
        | WS_MINIMIZEBOX
        | WS_MAXIMIZEBOX
        | WS_SIZEBOX
        | WS_CLIPSIBLINGS
        | WS_CLIPCHILDREN;
    let scale = miniquad::window::dpi_scale().max(1.0);
    // SetWindowPos sizes the *outer* window, but Ply lays out against the
    // client area, so ask Windows how much the sizing border adds and grow by
    // it — otherwise the canvas comes up a frame-width short of the design.
    let mut r = RECT {
        left: 0,
        top: 0,
        right: (logical_w * scale) as i32,
        bottom: (logical_h * scale) as i32,
    };
    // An explicit size means the window no longer fills the work area, so the
    // Restore glyph would lie and un-maximising would jump somewhere stale.
    RESTORE_RECT.set(None);
    unsafe {
        SetWindowLongPtrW(h, GWL_STYLE, style.0 as isize);
        let dpi = canvas_dpi();
        if AdjustWindowRectExForDpi(&mut r, style, false, WINDOW_EX_STYLE(0), dpi).is_err() {
            tracing::warn!("AdjustWindowRectExForDpi failed; window may be a few px short");
        }
        let (cx, cy) = (r.right - r.left, r.bottom - r.top);
        // Without SWP_FRAMECHANGED the non-client area is not recalculated and
        // the caption keeps painting until the window is moved.
        let _ = SetWindowPos(
            h,
            None,
            0,
            0,
            cx,
            cy,
            SET_WINDOW_POS_FLAGS(SWP_FRAMECHANGED.0 | SWP_NOMOVE.0 | SWP_NOZORDER.0),
        );
        tracing::debug!("window restyled frameless: {cx}x{cy}px @ {scale}x");
    }
}

/// Start an OS-driven window drag. Handing the drag to Windows via
/// `WM_NCLBUTTONDOWN`/`HTCAPTION` gets us snap-to-edge and Aero Snap for free,
/// which tracking the pointer ourselves would not.
///
/// This must be *posted*, never sent. `SendMessageW` runs `DefWindowProc`
/// inline, which enters Windows' modal drag loop right here — in the middle of
/// a frame. miniquad keeps redrawing during that loop off a `WM_TIMER`, so
/// `draw()` re-enters `begin_frame()` while our frame's GPU query is still
/// open, and macroquad aborts on `"Only one active query is allowed by
/// OpenGL"`. Posting hands the message to miniquad's own pump, so the drag loop
/// starts between frames instead of inside one.
pub fn begin_drag() {
    let Some(h) = hwnd() else { return };
    unsafe {
        // The pointer is captured by our client area from the button press;
        // Windows ignores the non-client drag unless we let go of it first.
        let _ = ReleaseCapture();

        // lParam carries the cursor position in *screen* coordinates, and the
        // drag loop tracks from it. Passing 0 (the corner of the screen) makes
        // the loop give up immediately and the window never moves.
        let mut p = POINT::default();
        if GetCursorPos(&mut p).is_err() {
            tracing::warn!("GetCursorPos failed; not starting drag");
            return;
        }
        // Windows' drag loop consumes every mouse message until the button
        // comes up, including the WM_LBUTTONUP itself — miniquad never sees it,
        // so Ply's pointer stays stuck in `Pressed` for the rest of the frame
        // loop's life. The next press then can't produce a PressedThisFrame
        // transition, `just_pressed()` stays false, and that drag is silently
        // ignored; the release after it unsticks the state, so attempts
        // alternate fail/succeed.
        //
        // Post ourselves the button-up we are about to stop receiving. It is
        // honest: from this instant Windows owns the pointer, and the UI should
        // consider nothing pressed. FIFO ordering matters — this is dispatched
        // before the drag starts, so the modal loop does not eat it. lParam is
        // 0 because miniquad's WM_LBUTTONUP arm ignores it and reports its own
        // tracked pointer position, so this cannot make the pointer jump.
        if PostMessageW(h, WM_LBUTTONUP, WPARAM(0), LPARAM(0)).is_err() {
            tracing::warn!("posting synthetic button-up failed; drag may stick");
        }

        let lp = LPARAM(((p.y as isize) << 16) | (p.x as isize & 0xffff));
        if PostMessageW(h, WM_NCLBUTTONDOWN, WPARAM(HTCAPTION as usize), lp).is_err() {
            tracing::warn!("posting window drag failed");
        }
        tracing::debug!("drag handed to Windows from ({},{})", p.x, p.y);
    }
}

/// Whether the window is maximised, either by us (filling the work area) or by
/// Windows itself (Win+Up, or Aero Snap to the top edge).
///
/// The remembered restore rect alone is not trusted: the user may have resized
/// an edge or snapped the window since. So while one is held the window rect is
/// compared against where a maximised window would sit; if they differ the
/// window is no longer maximised and the restore rect is dropped. That is two
/// cheap Win32 queries a frame, and frames only run on input.
pub fn is_maximized() -> bool {
    let Some(h) = hwnd() else { return false };
    if unsafe { IsZoomed(h) }.as_bool() {
        return true;
    }
    if RESTORE_RECT.get().is_none() {
        return false;
    }
    if IN_TRANSITION.get() {
        return true;
    }
    // A minimised window reports a rect far off-screen; it is still maximised
    // underneath and will come back that way.
    if unsafe { IsIconic(h) }.as_bool() {
        return true;
    }
    match (window_rect(h), maximised_target(h)) {
        (Some(now), Some(target)) if now == target => true,
        (Some(_), Some(_)) => {
            tracing::debug!("window no longer fills the work area; forgetting restore rect");
            leave_maximised(h, None);
            false
        }
        // Cannot tell; keep what we believed.
        _ => true,
    }
}

/// Fill the monitor's work area, or go back to the size and place it had.
pub fn toggle_maximize() {
    let Some(h) = hwnd() else { return };
    PENDING_DRAG.set(None);
    if unsafe { IsZoomed(h) }.as_bool() {
        // Maximised by Windows (Win+Up or snap), so let Windows undo it.
        unsafe {
            let _ = ShowWindow(h, SW_RESTORE);
        }
    } else if is_maximized() {
        let restore = RESTORE_RECT.get();
        leave_maximised(h, restore);
        tracing::debug!("window restored");
    } else {
        let Some(current) = window_rect(h) else {
            tracing::warn!("could not read the window rect; not maximising");
            return;
        };
        if enter_maximised(h, current) {
            tracing::debug!("window maximised to work area");
        } else {
            tracing::warn!("could not read the monitor work area; not maximising");
        }
    }
    miniquad::window::schedule_update();
}

/// A press on the title bar's empty space or brand: a double-click toggles
/// maximise, a single press starts a native drag. On a window we maximised the
/// drag is deferred to [`poll_titlebar_drag`], which restores the old size
/// under the pointer first, as Windows does for its own maximised windows.
pub fn titlebar_press() {
    let mut p = POINT::default();
    if unsafe { GetCursorPos(&mut p) }.is_err() {
        begin_drag();
        return;
    }
    let now = Instant::now();
    let window = Duration::from_millis(u64::from(unsafe { GetDoubleClickTime() }));
    let (cx, cy) = unsafe {
        (
            GetSystemMetrics(SM_CXDOUBLECLK),
            GetSystemMetrics(SM_CYDOUBLECLK),
        )
    };
    let double = LAST_TITLEBAR_PRESS
        .get()
        .is_some_and(|(t, q)| is_double_click(now - t, window, q, p, cx, cy));
    // A third press starts a new pair rather than toggling again.
    LAST_TITLEBAR_PRESS.set(if double { None } else { Some((now, p)) });
    if double {
        toggle_maximize();
        return;
    }
    let ours = hwnd().is_some_and(|h| !unsafe { IsZoomed(h) }.as_bool()) && is_maximized();
    if ours {
        PENDING_DRAG.set(Some(p));
    } else {
        begin_drag();
    }
}

/// Call once a frame. Finishes a drag deferred by [`titlebar_press`]: once the
/// pointer has moved past the system drag threshold with the button still
/// held, put the window back to its normal size under the pointer and hand the
/// drag to Windows. A release before that cancels it.
pub fn poll_titlebar_drag() {
    let Some(start) = PENDING_DRAG.get() else {
        return;
    };
    // GetKeyState follows the message queue (and swapped buttons), which is
    // what the press we are continuing came through.
    if unsafe { GetKeyState(i32::from(VK_LBUTTON.0)) } >= 0 {
        PENDING_DRAG.set(None);
        return;
    }
    let mut p = POINT::default();
    if unsafe { GetCursorPos(&mut p) }.is_err() {
        return;
    }
    let (dx, dy) = unsafe { (GetSystemMetrics(SM_CXDRAG), GetSystemMetrics(SM_CYDRAG)) };
    if (p.x - start.x).abs() <= dx && (p.y - start.y).abs() <= dy {
        return;
    }
    PENDING_DRAG.set(None);
    restore_under_cursor(p);
    begin_drag();
}

/// Restore the pre-maximise size so the drag that follows carries a
/// normal-sized window, keeping the pointer at the same relative x.
fn restore_under_cursor(cursor: POINT) {
    let Some(h) = hwnd() else { return };
    let Some(restore) = RESTORE_RECT.get() else {
        return;
    };
    let target = match (window_rect(h), work_area(h)) {
        (Some(maxed), Some(work)) => rect_under_cursor(maxed, restore, cursor, work),
        _ => restore,
    };
    leave_maximised(h, Some(target));
}

/// Whether a press at `now` is the second half of a double-click begun at
/// `first`, per the system's double-click time and rectangle (`cx` by `cy`,
/// centred on the first press).
fn is_double_click(
    since: Duration,
    window: Duration,
    first: POINT,
    now: POINT,
    cx: i32,
    cy: i32,
) -> bool {
    since <= window && (now.x - first.x).abs() <= cx / 2 && (now.y - first.y).abs() <= cy / 2
}

/// Where a window we maximised goes back to when dragged: `restore`'s size,
/// placed so the pointer sits at the same fraction of the width (and the same
/// distance below the top) as it did on the maximised window `maxed`, then
/// clamped onto the work area. The pointer stays inside the result as long as
/// it is inside `work`.
fn rect_under_cursor(maxed: RECT, restore: RECT, cursor: POINT, work: RECT) -> RECT {
    // `clamp` panics when min > max; with no usable work area, leave it be.
    if is_empty(work) {
        return restore;
    }
    let w = (restore.right - restore.left)
        .min(work.right - work.left)
        .max(1);
    let h = (restore.bottom - restore.top)
        .min(work.bottom - work.top)
        .max(1);
    let maxed_w = (maxed.right - maxed.left).max(1);
    let frac = f64::from(cursor.x - maxed.left) / f64::from(maxed_w);
    let left = cursor.x - (frac * f64::from(w)).round() as i32;
    let top = maxed.top;
    let left = left.clamp(work.left, work.right - w);
    let top = top.clamp(work.top, work.bottom - h);
    RECT {
        left,
        top,
        right: left + w,
        bottom: top + h,
    }
}

fn is_empty(r: RECT) -> bool {
    r.right <= r.left || r.bottom <= r.top
}

fn window_rect(h: HWND) -> Option<RECT> {
    let mut r = RECT::default();
    unsafe { GetWindowRect(h, &mut r) }.ok().map(|()| r)
}

/// The work area (monitor minus taskbar) of the monitor the window is mostly
/// on, in physical pixels.
fn work_area(h: HWND) -> Option<RECT> {
    monitor_work_area(unsafe { MonitorFromWindow(h, MONITOR_DEFAULTTONEAREST) })
}

fn monitor_work_area(monitor: HMONITOR) -> Option<RECT> {
    let mut info = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    unsafe { GetMonitorInfoW(monitor, &mut info) }
        .as_bool()
        .then_some(info.rcWork)
}

/// Where the window sits when maximised by us on its current monitor: exactly
/// the work area, since the sizing border is removed while maximised.
fn maximised_target(h: HWND) -> Option<RECT> {
    work_area(h).filter(|w| !is_empty(*w))
}

/// Maximise by hand: remember `restore`, drop the sizing border and cover the
/// work area exactly.
///
/// The border has to go rather than hang off the work area. Windows clips its
/// own maximised windows to the monitor, but ours is an ordinary popup, so an
/// overhanging border would land on a neighbouring monitor, take its clicks
/// and show resize cursors there. Removing `WS_SIZEBOX` (instead of clipping
/// with `SetWindowRgn`) makes the window rect *equal* the work area, so there
/// is no off-screen geometry at all, the edges show no resize cursors (as on a
/// native maximised window), [`is_maximized`] can compare against `rcWork`
/// directly, and there is no window region to forget to clear. Every way out
/// goes through [`leave_maximised`], which puts the border back.
fn enter_maximised(h: HWND, restore: RECT) -> bool {
    let Some(target) = maximised_target(h) else {
        return false;
    };
    // Record the restore rect first so a frame run from inside SetWindowPos
    // already sees the window as maximised.
    RESTORE_RECT.set(Some(restore));
    IN_TRANSITION.set(true);
    set_window_rect_framed(h, Some(target), false);
    IN_TRANSITION.set(false);
    true
}

/// Leave our maximise: forget the restore rect, put the sizing border back and
/// move to `r` (or stay put if `None`). The only way `RESTORE_RECT` is cleared
/// while maximised, apart from [`make_frameless`], which sets the full style
/// itself, so the window cannot be left without its border.
fn leave_maximised(h: HWND, r: Option<RECT>) {
    RESTORE_RECT.set(None);
    IN_TRANSITION.set(true);
    set_window_rect_framed(h, r, true);
    IN_TRANSITION.set(false);
}

/// Add or remove `WS_SIZEBOX`, then move to `r` with `SWP_FRAMECHANGED` so the
/// non-client area is recalculated for the new style.
fn set_window_rect_framed(h: HWND, r: Option<RECT>, sizing_border: bool) {
    unsafe {
        let style = WINDOW_STYLE(GetWindowLongPtrW(h, GWL_STYLE) as u32);
        let style = if sizing_border {
            style | WS_SIZEBOX
        } else {
            style & !WS_SIZEBOX
        };
        SetWindowLongPtrW(h, GWL_STYLE, style.0 as isize);
        let mut flags = SWP_NOZORDER.0 | SWP_NOACTIVATE.0 | SWP_FRAMECHANGED.0;
        let r = r.unwrap_or_else(|| {
            flags |= SWP_NOMOVE.0 | SWP_NOSIZE.0;
            RECT::default()
        });
        let _ = SetWindowPos(
            h,
            None,
            r.left,
            r.top,
            r.right - r.left,
            r.bottom - r.top,
            SET_WINDOW_POS_FLAGS(flags),
        );
    }
}

/// The DPI the canvas is laid out at: miniquad's `dpi_scale()`, which is fixed
/// for the life of the process and is what [`make_frameless`] scales by.
pub fn canvas_dpi() -> u32 {
    (96.0 * miniquad::window::dpi_scale().max(1.0)).round() as u32
}

/// The window's normal (not maximised) outer rect in physical pixels, and
/// whether it is currently maximised, for saving. `None` while minimised,
/// before the window exists, or when Windows maximised it before we ever saw
/// its normal rect.
pub fn placement() -> Option<(RECT, bool)> {
    let h = hwnd()?;
    if unsafe { IsIconic(h) }.as_bool() {
        return None;
    }
    if unsafe { IsZoomed(h) }.as_bool() {
        return LAST_NORMAL_RECT.get().map(|r| (r, true));
    }
    if is_maximized() {
        return RESTORE_RECT.get().map(|r| (r, true));
    }
    let r = window_rect(h)?;
    LAST_NORMAL_RECT.set(Some(r));
    Some((r, false))
}

/// Put the window back where it was saved. `normal` (outer rect, physical
/// pixels) is shrunk and moved onto the work area of the monitor it overlaps
/// most, or the nearest one if that monitor is gone, so it always comes up
/// fully visible. If `maximized`, the window then fills that monitor's work
/// area with `normal` kept as the restore rect, so un-maximising goes back to
/// it.
pub fn restore_placement(normal: RECT, maximized: bool) {
    let Some(h) = hwnd() else { return };
    let monitor = unsafe { MonitorFromRect(&normal, MONITOR_DEFAULTTONEAREST) };
    let Some(work) = monitor_work_area(monitor) else {
        tracing::warn!("no monitor work area; keeping the default window placement");
        return;
    };
    let r = fit_onto_work_area(normal, work);
    leave_maximised(h, Some(r));
    LAST_NORMAL_RECT.set(Some(r));
    if maximized {
        enter_maximised(h, r);
    }
    tracing::debug!(
        "window placement restored: {}x{} at ({},{}), maximised: {maximized}",
        r.right - r.left,
        r.bottom - r.top,
        r.left,
        r.top
    );
}

/// Win32 window coordinates and sizes are 16-bit at heart; anything outside
/// this is a hand-edited or corrupt `ui.toml`, not a real window.
const WIN32_COORD_MAX: i32 = 32767;

/// The smallest window a restored geometry may produce, in points. Below this
/// the layout is unusable, and a saved size that small is more likely a mistake
/// than a choice.
const MIN_RESTORED_PT: (i32, i32) = (480, 320);

/// The saved normal rect, rescaled from `saved_dpi` to `canvas_dpi` so the
/// window keeps its size in points if the display scale changed between runs,
/// and grown to at least [`MIN_RESTORED_PT`]. `None` if the saved values are
/// outside what Win32 can represent, so hand-edited numbers can neither
/// overflow the arithmetic nor place the window somewhere absurd.
///
/// A missing or implausible `saved_dpi` (outside 48..=960) means "measured at
/// the current DPI": the size is kept as is rather than scaled by nonsense.
pub fn saved_normal_rect(
    x: i32,
    y: i32,
    width: i32,
    height: i32,
    saved_dpi: u32,
    canvas_dpi: u32,
) -> Option<RECT> {
    let coord = -WIN32_COORD_MAX..=WIN32_COORD_MAX;
    let size = 1..=WIN32_COORD_MAX;
    if !coord.contains(&x)
        || !coord.contains(&y)
        || !size.contains(&width)
        || !size.contains(&height)
    {
        return None;
    }
    let canvas = i64::from(canvas_dpi.max(1));
    let from = if (48..=960).contains(&saved_dpi) {
        i64::from(saved_dpi)
    } else {
        canvas
    };
    let px = |v: i32, at: i64| i64::from(v) * canvas / at;
    let fit =
        |v: i64, min_pt: i32| v.max(px(min_pt, 96)).clamp(1, i64::from(WIN32_COORD_MAX)) as i32;
    let w = fit(px(width, from), MIN_RESTORED_PT.0);
    let h = fit(px(height, from), MIN_RESTORED_PT.1);
    Some(RECT {
        left: x,
        top: y,
        right: x + w,
        bottom: y + h,
    })
}

/// `r` shrunk to fit `work` if it is larger, then moved the least distance
/// that puts it wholly inside.
fn fit_onto_work_area(r: RECT, work: RECT) -> RECT {
    // `clamp` panics when min > max; with no usable work area, leave it be.
    if is_empty(work) {
        return r;
    }
    let w = (r.right - r.left).clamp(1, (work.right - work.left).max(1));
    let h = (r.bottom - r.top).clamp(1, (work.bottom - work.top).max(1));
    let left = r.left.clamp(work.left, work.right - w);
    let top = r.top.clamp(work.top, work.bottom - h);
    RECT {
        left,
        top,
        right: left + w,
        bottom: top + h,
    }
}

pub fn minimize() {
    let Some(h) = hwnd() else { return };
    unsafe {
        let _ = ShowWindow(h, SW_MINIMIZE);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(left: i32, top: i32, right: i32, bottom: i32) -> RECT {
        RECT {
            left,
            top,
            right,
            bottom,
        }
    }

    const WORK: RECT = RECT {
        left: 0,
        top: 0,
        right: 1920,
        bottom: 1040,
    };

    #[test]
    fn restored_window_keeps_pointer_at_same_fraction() {
        let maxed = rect(-8, -8, 1928, 1048);
        // 968 wide, with the pointer halfway across the maximised window.
        let restore = rect(300, 200, 1268, 868);
        let r = rect_under_cursor(maxed, restore, POINT { x: 960, y: 10 }, WORK);
        assert_eq!(r.right - r.left, 968);
        assert_eq!(r.bottom - r.top, 668);
        assert!((r.left + 484 - 960).abs() <= 1, "{r:?}");
    }

    #[test]
    fn restored_window_is_clamped_onto_work_area() {
        let maxed = rect(-8, -8, 1928, 1048);
        let restore = rect(300, 200, 1268, 868);
        for x in [0, 5, 1915, 1919] {
            let p = POINT { x, y: 10 };
            let r = rect_under_cursor(maxed, restore, p, WORK);
            assert!(r.left >= WORK.left && r.right <= WORK.right, "{x}: {r:?}");
            assert!(r.top >= WORK.top && r.bottom <= WORK.bottom, "{x}: {r:?}");
            assert!(
                r.left <= p.x && p.x <= r.right,
                "pointer must stay on the window"
            );
        }
    }

    #[test]
    fn restored_window_larger_than_work_area_shrinks() {
        let maxed = rect(-8, -8, 1928, 1048);
        let restore = rect(0, 0, 3000, 2000);
        let r = rect_under_cursor(maxed, restore, POINT { x: 100, y: 10 }, WORK);
        assert_eq!(r, WORK);
    }

    #[test]
    fn empty_work_area_does_not_panic() {
        let maxed = rect(0, 0, 1920, 1040);
        let restore = rect(300, 200, 1268, 868);
        let p = POINT { x: 10, y: 10 };
        assert_eq!(
            rect_under_cursor(maxed, restore, p, rect(0, 0, 0, 0)),
            restore
        );
        assert_eq!(
            rect_under_cursor(maxed, restore, p, rect(5, 5, 5, 900)),
            restore
        );
    }

    #[test]
    fn saved_rect_on_screen_is_kept() {
        let r = rect(100, 100, 1068, 768);
        assert_eq!(fit_onto_work_area(r, WORK), r);
    }

    #[test]
    fn saved_rect_off_screen_is_pulled_back() {
        // Saved on a monitor to the left that is no longer attached.
        let r = fit_onto_work_area(rect(-1500, 300, -532, 968), WORK);
        assert_eq!(r, rect(0, 300, 968, 968));
        // Hanging off the bottom-right corner.
        let r = fit_onto_work_area(rect(1500, 900, 2468, 1568), WORK);
        assert_eq!(r, rect(952, 372, 1920, 1040));
    }

    #[test]
    fn saved_rect_larger_than_work_area_shrinks() {
        let r = fit_onto_work_area(rect(-50, -50, 2500, 1600), WORK);
        assert_eq!(r, WORK);
    }

    #[test]
    fn saved_rect_is_rescaled_for_a_new_dpi() {
        // 968x668pt saved at 150%, opened at 100%.
        let r = saved_normal_rect(10, 20, 1452, 1002, 144, 96);
        assert_eq!(r, Some(rect(10, 20, 978, 688)));
        assert_eq!(
            saved_normal_rect(10, 20, 1452, 1002, 144, 144),
            Some(rect(10, 20, 1462, 1022))
        );
        // Unknown DPI: keep the size.
        assert_eq!(
            saved_normal_rect(10, 20, 968, 668, 0, 96),
            Some(rect(10, 20, 978, 688))
        );
    }

    #[test]
    fn saved_rect_gets_a_minimum_size() {
        assert_eq!(
            saved_normal_rect(0, 0, 10, 10, 96, 96),
            Some(rect(0, 0, 480, 320))
        );
        // At 200% the minimum is in points, so twice the pixels.
        assert_eq!(
            saved_normal_rect(0, 0, 10, 10, 192, 192),
            Some(rect(0, 0, 960, 640))
        );
    }

    #[test]
    fn out_of_range_saved_values_are_rejected() {
        assert_eq!(saved_normal_rect(0, 0, 0, 668, 96, 96), None);
        assert_eq!(saved_normal_rect(0, 0, 968, -5, 96, 96), None);
        assert_eq!(saved_normal_rect(40000, 0, 968, 668, 96, 96), None);
        assert_eq!(saved_normal_rect(0, i32::MIN, 968, 668, 96, 96), None);
        assert_eq!(saved_normal_rect(0, 0, i32::MAX, 668, 96, 96), None);
        // Huge DPI ratios saturate rather than overflow.
        let r = saved_normal_rect(32767, 0, 32767, 668, 48, 960).unwrap();
        assert_eq!(r.right - r.left, 32767);
    }

    #[test]
    fn empty_work_area_leaves_saved_rect_alone() {
        let r = rect(100, 100, 1068, 768);
        assert_eq!(fit_onto_work_area(r, rect(0, 0, 0, 0)), r);
    }

    #[test]
    fn double_click_needs_time_and_nearness() {
        let ms = Duration::from_millis;
        let a = POINT { x: 100, y: 100 };
        let near = POINT { x: 102, y: 101 };
        let far = POINT { x: 110, y: 100 };
        assert!(is_double_click(ms(200), ms(500), a, near, 4, 4));
        assert!(!is_double_click(ms(600), ms(500), a, near, 4, 4));
        assert!(!is_double_click(ms(200), ms(500), a, far, 4, 4));
    }
}
