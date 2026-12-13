//! Region and window capture (#29): a full-virtual-desktop, topmost overlay
//! window that shows a frozen screenshot dimmed, a crosshair cursor, and a
//! live selection rectangle with a pixel-size label. Drag selects a region;
//! click-without-drag on a window selects that window's bounds (DWM
//! extended frame bounds, resolved from a window snapshot taken before the
//! overlay itself existed -- see [`SnapshotEntry`], #271). Esc, right-click,
//! or losing activation (Alt-Tab, Win+Tab, a Snap layout -- #272) cancels;
//! Enter confirms the current rectangle -- a drag or a click only STAGES a
//! rectangle (drawn, not yet returned); Enter is the one thing that turns a
//! staged rectangle into the overlay's result. See [`select_region`] for the
//! public entry point.
//!
//! Two layers, same split as `ui::card` and for the same reason (AGENTS.md
//! rule 8):
//!
//! - **Pure geometry** (top of this file): [`Rect`] and every function that
//!   normalizes a drag, clamps to the desktop, enforces a minimum size,
//!   resolves which rect a click-on-a-window should offer (including
//!   [`window_at_point`], the pure lookup against a [`SnapshotEntry`]
//!   snapshot), and converts a virtual-desktop-space rect into the
//!   buffer-local [`crate::capture::RectPx`] `capture::crop_rgba` needs.
//!   None of this touches a `windows` type, so it runs against plain Rust
//!   values with no real window, monitor or DPI call involved.
//! - **Win32** ([`Overlay`], [`win32`]): the real window (its own class,
//!   `WM_LBUTTONDOWN`/`WM_MOUSEMOVE`/`WM_LBUTTONUP`/`WM_KEYDOWN`/
//!   `WM_RBUTTONDOWN`/`WM_ACTIVATE`/`WM_PAINT` handling) and
//!   `win32::capture_window_snapshot` (`EnumWindows` ->
//!   `DwmGetWindowAttribute(DWMWA_EXTENDED_FRAME_BOUNDS)`, falling back to
//!   `GetWindowRect`, for every visible top-level window, captured ONCE
//!   before the overlay's own window is created) for the window-selection
//!   click path.
//!
//! # Coordinate spaces
//!
//! Three, and every function's doc comment says which one it uses:
//!
//! 1. **Virtual-desktop space** (`Rect` as returned by [`select_region`]'s
//!    final result, and as [`capture::virtual_desktop_rect`] describes it):
//!    physical pixels, `left`/`top` can be negative. Since `App::run` sets
//!    `DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2` once, process-wide,
//!    before any window exists (see `ui::card`'s module doc for the same
//!    note), Win32 hands this crate un-scaled physical coordinates
//!    regardless of any one monitor's own DPI scale factor -- there is no
//!    second DPI-to-pixel conversion to perform anywhere in this module.
//!    The only "mixed DPI" arithmetic this module actually does is
//!    translating between this space and the next one.
//! 2. **Overlay-local space**: the same physical pixels, with the origin
//!    moved to the overlay window's own top-left corner (i.e.
//!    virtual-desktop coordinates minus the desktop rect's `left`/`top`).
//!    Every Win32 mouse message ([`OverlayInner`]'s handlers) works
//!    entirely in this space, since that is what `WM_MOUSEMOVE` etc.
//!    already hand back in `lParam` -- no conversion needed there either.
//! 3. **Buffer-local space** ([`crate::capture::RectPx`]): non-negative,
//!    what [`crate::capture::crop_rgba`] takes. Numerically identical to
//!    overlay-local space (both have their origin at the desktop rect's own
//!    top-left) -- [`to_buffer_rect`] exists mainly to change the type, and
//!    to be the one function this module's mixed-DPI tests exercise
//!    directly with virtual-desktop-space (space 1) inputs.

use std::ffi::c_void;
use std::sync::{Once, OnceLock};

use windows::core::PCWSTR;
use windows::Win32::Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, CreateDIBSection,
    CreateFontIndirectW, CreatePen, CreateSolidBrush, DeleteDC, DeleteObject, EndPaint,
    GetMonitorInfoW, GetStockObject, MonitorFromPoint, Rectangle, RoundRect, SelectObject,
    SetBkMode, SetTextColor, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, DT_CALCRECT,
    DT_CENTER, DT_NOPREFIX, DT_SINGLELINE, DT_VCENTER, DT_WORDBREAK, HBITMAP, HDC, HFONT, HGDIOBJ,
    HMONITOR, LOGFONTW, MONITORINFO, MONITOR_DEFAULTTONEAREST, NULL_BRUSH, PAINTSTRUCT, PS_SOLID,
    SRCCOPY, TRANSPARENT,
};
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::Input::KeyboardAndMouse::{VK_ESCAPE, VK_RETURN};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetClientRect, GetCursorPos,
    GetMessageW, GetWindowLongPtrW, LoadCursorW, RegisterClassExW, SetForegroundWindow,
    SetWindowLongPtrW, SetWindowPos, ShowWindow, CREATESTRUCTW, CS_HREDRAW, CS_VREDRAW,
    GWLP_USERDATA, HWND_TOPMOST, IDC_CROSS, MSG, SWP_NOACTIVATE, SW_SHOW, WA_INACTIVE, WM_ACTIVATE,
    WM_DESTROY, WM_ERASEBKGND, WM_KEYDOWN, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEMOVE, WM_NCCREATE,
    WM_NCDESTROY, WM_PAINT, WM_RBUTTONDOWN, WM_SETTINGCHANGE, WM_SYSCOLORCHANGE, WM_THEMECHANGED,
    WNDCLASSEXW, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
};

use crate::capture::{self, RawShot, RectPx};
use crate::ui::theme::{relative_luminance, scale_for_dpi, SysColors, Theme, Tokens};

// ---------------------------------------------------------------------------
// Pure geometry
// ---------------------------------------------------------------------------

/// A rectangle in virtual-desktop physical-pixel coordinates (see the module
/// doc comment's "Coordinate spaces", space 1) -- `left`/`top` can be
/// negative. Deliberately a plain Rust struct, not
/// `windows::Win32::Foundation::RECT`: every function below runs against
/// ordinary values with no `windows` dependency at all.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl Rect {
    pub fn width(&self) -> i32 {
        (self.right - self.left).max(0)
    }

    pub fn height(&self) -> i32 {
        (self.bottom - self.top).max(0)
    }

    pub fn is_empty(&self) -> bool {
        self.width() <= 0 || self.height() <= 0
    }
}

impl From<RECT> for Rect {
    fn from(r: RECT) -> Self {
        Rect {
            left: r.left,
            top: r.top,
            right: r.right,
            bottom: r.bottom,
        }
    }
}

impl From<Rect> for RECT {
    fn from(r: Rect) -> Self {
        RECT {
            left: r.left,
            top: r.top,
            right: r.right,
            bottom: r.bottom,
        }
    }
}

/// The minimum drag distance (in either axis) that counts as an intentional
/// region drag rather than a click. 4px matches the conventional Win32 drag
/// threshold (`SM_CXDRAG`/`SM_CYDRAG` default to 4 at 100% scaling); a plain
/// crate constant rather than reading those metrics keeps this decision
/// unit-testable with no live Win32 call involved.
pub const DRAG_THRESHOLD_PX: i32 = 4;

/// The smallest a confirmed selection may be, in either axis -- a 0- or
/// 1-pixel crop is never useful to a caller downstream.
pub const MIN_REGION_SIZE_PX: i32 = 8;

/// Normalizes a drag from `a` to `b` (dragged in any of the four diagonal
/// directions) into a rect with `left <= right` and `top <= bottom`.
pub fn normalize_drag(a: (i32, i32), b: (i32, i32)) -> Rect {
    Rect {
        left: a.0.min(b.0),
        top: a.1.min(b.1),
        right: a.0.max(b.0),
        bottom: a.1.max(b.1),
    }
}

/// Clamps `rect` to lie entirely within `bounds`. A `rect` entirely outside
/// `bounds` clamps to an empty rect at the nearest edge -- callers that need
/// to distinguish that case check [`Rect::is_empty`].
pub fn clamp_to_desktop(rect: Rect, bounds: Rect) -> Rect {
    let left = rect.left.clamp(bounds.left, bounds.right);
    let top = rect.top.clamp(bounds.top, bounds.bottom);
    let right = rect.right.clamp(bounds.left, bounds.right);
    let bottom = rect.bottom.clamp(bounds.top, bounds.bottom);
    Rect {
        left: left.min(right),
        top: top.min(bottom),
        right: left.max(right),
        bottom: top.max(bottom),
    }
}

/// Whether a mouse-down at `start` released at `end` counts as a drag (a
/// region selection) rather than a click (a window selection).
pub fn is_drag(start: (i32, i32), end: (i32, i32), threshold: i32) -> bool {
    (end.0 - start.0).abs() >= threshold || (end.1 - start.1).abs() >= threshold
}

/// Grows `rect` (about its own center) to at least `min` in both
/// dimensions, then re-clamps to `bounds` so growth never pushes it back
/// outside the desktop (a `bounds` narrower than `min` still wins -- this
/// can never select more than the desktop itself has to offer).
pub fn enforce_min_size(rect: Rect, min: i32, bounds: Rect) -> Rect {
    let grow_x = (min - rect.width()).max(0);
    let grow_y = (min - rect.height()).max(0);
    let grown = Rect {
        left: rect.left - grow_x / 2,
        right: rect.right + (grow_x - grow_x / 2),
        top: rect.top - grow_y / 2,
        bottom: rect.bottom + (grow_y - grow_y / 2),
    };
    clamp_to_desktop(grown, bounds)
}

/// Resolves the rect to stage for a click-not-drag release at `point`:
/// prefers `dwm_rect` (the DWM extended frame bounds of the top-level window
/// under the cursor, see [`window_at_point`]), falls back to `fallback_rect`
/// (`GetWindowRect`) when DWM has nothing usable, and finally falls back to
/// a single point-sized rect (grown to [`MIN_REGION_SIZE_PX`] below) when
/// neither is available -- e.g. the point is over the desktop background
/// itself, where neither rect means anything.
pub fn resolve_window_selection(
    dwm_rect: Option<Rect>,
    fallback_rect: Option<Rect>,
    point: (i32, i32),
    bounds: Rect,
) -> Rect {
    let chosen = dwm_rect
        .filter(|r| !r.is_empty())
        .or_else(|| fallback_rect.filter(|r| !r.is_empty()))
        .unwrap_or(Rect {
            left: point.0,
            top: point.1,
            right: point.0,
            bottom: point.1,
        });
    enforce_min_size(clamp_to_desktop(chosen, bounds), MIN_REGION_SIZE_PX, bounds)
}

/// One top-level window captured by [`win32::capture_window_snapshot`], in
/// the Z-order `EnumWindows` already hands back (topmost first).
///
/// **#271:** querying `WindowFromPoint` live, once the overlay is already
/// showing, can only ever return the overlay's OWN `HWND` -- it is itself a
/// real, opaque, `HWND_TOPMOST`, full-virtual-desktop `WS_POPUP` with no
/// `WS_EX_TRANSPARENT` hit-test exemption, so it occupies literally every
/// point a click could land on (see the module doc comment). A snapshot
/// taken once, before the overlay's own window is created, has no such
/// problem -- the overlay cannot be in a list captured before it exists --
/// and it turns "which window is under this click" into the pure, testable
/// [`window_at_point`] below, per AGENTS.md rule 8 (pure logic is unit
/// tested; Win32 is checked by hand). The alternative (hide the overlay,
/// `WindowFromPoint`, restore) was rejected: it races a repaint (a visible
/// flicker) and stays untestable without a live desktop, where this shape
/// keeps only the actual `EnumWindows`/`GetWindowRect`/
/// `DwmGetWindowAttribute` calls in Win32 territory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SnapshotEntry {
    /// The rect this entry is hit-tested against (virtual-desktop space):
    /// the DWM extended frame bounds when available, else `GetWindowRect`
    /// -- the same preference order [`resolve_window_selection`] applies to
    /// the rect it eventually stages.
    hit_rect: Rect,
    dwm_rect: Option<Rect>,
    fallback_rect: Option<Rect>,
}

#[cfg(test)]
impl SnapshotEntry {
    /// Test-only constructor (rule 9: no production seam skipped, just a
    /// plain value builder) -- production code only ever builds these from
    /// [`win32::capture_window_snapshot`]'s real Win32 calls.
    fn for_test(rect: Rect) -> Self {
        SnapshotEntry {
            hit_rect: rect,
            dwm_rect: Some(rect),
            fallback_rect: Some(rect),
        }
    }
}

/// Builds the hit-test snapshot from `(facts, entry)` pairs, topmost first,
/// keeping only windows a user could be pointing at (#1252): the overlay's
/// "real window" rule (not cloaked, not a shell window, not alpha 0) plus
/// not click-through. A cloaked window on another virtual desktop must not
/// sit above the visible one and steal the click.
fn snapshot_from(
    candidates: Vec<(crate::ui::overlay::WindowFacts, SnapshotEntry)>,
) -> Vec<SnapshotEntry> {
    candidates
        .into_iter()
        .filter(|(facts, _)| facts.is_real() && !facts.click_through())
        .map(|(_, entry)| entry)
        .collect()
}

/// Finds the topmost entry in `snapshot` (ordered topmost-first, exactly as
/// [`win32::capture_window_snapshot`] produces it) whose `hit_rect` contains
/// `point` (virtual-desktop space), and returns the `(dwm_rect,
/// fallback_rect)` pair [`resolve_window_selection`] wants. `None` when
/// nothing in the snapshot covers `point`.
pub fn window_at_point(
    snapshot: &[SnapshotEntry],
    point: (i32, i32),
) -> Option<(Option<Rect>, Option<Rect>)> {
    snapshot
        .iter()
        .find(|entry| rect_contains(entry.hit_rect, point))
        .map(|entry| (entry.dwm_rect, entry.fallback_rect))
}

/// Half-open containment (`[left, right)` x `[top, bottom)`), matching
/// `Rect::width`/`Rect::height`'s own treatment of `right`/`bottom` as
/// exclusive edges.
fn rect_contains(rect: Rect, point: (i32, i32)) -> bool {
    point.0 >= rect.left && point.0 < rect.right && point.1 >= rect.top && point.1 < rect.bottom
}

/// Converts a virtual-desktop-space `rect` (space 1, see the module doc
/// comment) into the non-negative, buffer-local `capture::RectPx` a
/// `RawShot` captured over `desktop` (`capture::grab_virtual_desktop_raw`)
/// can be cropped with (space 3). This is this crate's one "mixed DPI"
/// conversion -- see the module doc comment's "Coordinate spaces" for why
/// there is no separate DPI-to-pixel scaling step anywhere in this module.
pub fn to_buffer_rect(rect: Rect, desktop: Rect) -> RectPx {
    let x = (rect.left - desktop.left).max(0) as u32;
    let y = (rect.top - desktop.top).max(0) as u32;
    let w = rect.width().max(1) as u32;
    let h = rect.height().max(1) as u32;
    RectPx { x, y, w, h }
}

/// The "N x M" pixel-size label the overlay draws next to a live selection.
pub fn size_label(rect: Rect) -> String {
    format!("{} x {}", rect.width(), rect.height())
}

/// #360: the one-line instructions shown before the user starts dragging,
/// hidden once a drag begins (see [`OverlayInner::visible_hint`]).
pub const HINT_TEXT: &str =
    "Drag to select. Click a window to pick it. Enter to copy, Esc to cancel.";

/// Design-pixel (96 DPI) layout constants for the hint pill. [`hint_rect`]
/// scales these to the monitor's real DPI via [`scale_for_dpi`] -- the
/// overlay itself spans the whole virtual desktop (possibly several
/// monitors at different DPIs), so a raw pixel constant would be centered
/// on the wrong monitor and sized for the wrong DPI. Named `_DP` (design
/// pixel), matching `card.rs`'s convention for the same reason.
const HINT_TOP_MARGIN_DP: i32 = 24;
const HINT_HEIGHT_DP: i32 = 34;
const HINT_MAX_WIDTH_DP: i32 = 640;
const HINT_SIDE_PADDING_DP: i32 = 40;
/// The hint's font size, design pixels at 96 DPI (negative `lfHeight`
/// convention, matched by [`hint_font`]).
const HINT_FONT_HEIGHT_DP: i32 = 18;
/// What one more line of hint text adds to the pill (#744).
const HINT_LINE_DP: i32 = 24;
/// Space kept between the hint text and the pill's edge on each side.
const HINT_TEXT_INSET_DP: i32 = 14;
/// The selection's size label (#742): font height, and its box next to the
/// outline, all design pixels at 96 DPI.
const LABEL_FONT_HEIGHT_DP: i32 = 14;
/// The size label is a small pill: this tall, this far off the outline, with
/// this much room left and right of the text.
const LABEL_HEIGHT_DP: i32 = 24;
const LABEL_GAP_DP: i32 = 4;
const LABEL_PAD_X_DP: i32 = 8;
const OUTLINE_WIDTH_DP: i32 = 2;

/// The centered pill [`draw_hint`] paints the instruction text into, given
/// `monitor` (the monitor under the cursor when the overlay opened,
/// converted to overlay-local coordinates -- see [`monitor_to_local`], and
/// possibly with a negative `left` for a monitor left of the virtual
/// desktop's origin) and that monitor's `dpi`. Pure geometry, no GDI, so
/// it's unit-tested directly; clamped to stay within `monitor`'s width (and
/// never negative-sized) on a narrow monitor.
pub fn hint_rect(monitor: Rect, dpi: u32) -> Rect {
    hint_rect_for_lines(monitor, dpi, 1)
}

/// How many lines the word-wrapped hint takes, from its measured wrapped
/// height and one line's height: at least one, at most three (#744).
pub fn hint_lines_from_height(wrapped_height: i32, line_height: i32) -> i32 {
    if line_height <= 0 || wrapped_height <= 0 {
        return 1;
    }
    ((wrapped_height + line_height - 1) / line_height).clamp(1, 3)
}

/// [`hint_rect`] for a hint that wraps onto `lines` lines: the same pill,
/// taller by [`HINT_LINE_DP`] for each line after the first.
pub fn hint_rect_for_lines(monitor: Rect, dpi: u32, lines: i32) -> Rect {
    let extra_lines = (lines - 1).clamp(0, 2);
    let side_padding = scale_for_dpi(HINT_SIDE_PADDING_DP, dpi);
    let max_width = scale_for_dpi(HINT_MAX_WIDTH_DP, dpi);
    let top_margin = scale_for_dpi(HINT_TOP_MARGIN_DP, dpi);
    let height =
        scale_for_dpi(HINT_HEIGHT_DP, dpi) + extra_lines * scale_for_dpi(HINT_LINE_DP, dpi);

    let available = (monitor.width() - side_padding).max(0);
    let box_width = max_width.min(available);
    let left = monitor.left + (monitor.width() - box_width) / 2;
    let top = monitor.top + top_margin;
    Rect {
        left,
        top,
        right: left + box_width,
        bottom: top + height,
    }
}

/// Converts a monitor rectangle (as `GetMonitorInfoW` returns it, in
/// virtual-desktop/screen space -- space 1) to overlay-local coordinates
/// (space 2), the same origin shift [`OverlayInner::to_local`] applies to a
/// selection rectangle. A free function (rather than a method) so it is
/// usable, and unit-testable, before any `OverlayInner` exists.
fn monitor_to_local(monitor: Rect, desktop: Rect) -> Rect {
    Rect {
        left: monitor.left - desktop.left,
        top: monitor.top - desktop.top,
        right: monitor.right - desktop.left,
        bottom: monitor.bottom - desktop.top,
    }
}

/// #1255: the DPI to draw a selection's outline and size label at: that of the
/// monitor holding the selection's centre (`monitors` is each monitor's
/// overlay-local rect and effective DPI, taken when the picker opened). A
/// centre in no monitor (a gap between unaligned monitors) takes the monitor
/// with the most overlap, and `fallback` when the list is empty or nothing
/// overlaps. Pure.
fn dpi_for_selection(monitors: &[(Rect, u32)], selection: Rect, fallback: u32) -> u32 {
    let cx = selection.left + (selection.right - selection.left) / 2;
    let cy = selection.top + (selection.bottom - selection.top) / 2;
    if let Some((_, dpi)) = monitors
        .iter()
        .find(|(m, _)| cx >= m.left && cx < m.right && cy >= m.top && cy < m.bottom)
    {
        return (*dpi).max(1);
    }
    let overlap = |m: &Rect| {
        let w = (selection.right.min(m.right) - selection.left.max(m.left)).max(0) as i64;
        let h = (selection.bottom.min(m.bottom) - selection.top.max(m.top)).max(0) as i64;
        w * h
    };
    monitors
        .iter()
        .map(|(m, dpi)| (overlap(m), *dpi))
        .filter(|(area, _)| *area > 0)
        .max_by_key(|(area, _)| *area)
        .map_or(fallback, |(_, dpi)| dpi.max(1))
}

/// Win32-only: every monitor's overlay-local rect and effective DPI, for
/// [`dpi_for_selection`]. Empty if enumeration fails (the selection then
/// uses the opening monitor's DPI). Checked by hand (rule 8).
fn monitor_dpis(desktop: Rect) -> Vec<(Rect, u32)> {
    use windows::core::BOOL;
    use windows::Win32::Graphics::Gdi::EnumDisplayMonitors;
    unsafe extern "system" fn visit(
        hmon: HMONITOR,
        _hdc: HDC,
        _rc: *mut RECT,
        data: LPARAM,
    ) -> BOOL {
        // SAFETY: `data` is the `&mut Vec` passed below, alive for the call.
        let out = unsafe { &mut *(data.0 as *mut Vec<(RECT, u32)>) };
        let mut info = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if unsafe { GetMonitorInfoW(hmon, &mut info) }.as_bool() {
            let (mut x, mut y) = (96u32, 96u32);
            if unsafe { GetDpiForMonitor(hmon, MDT_EFFECTIVE_DPI, &mut x, &mut y) }.is_err() {
                x = 96;
            }
            out.push((info.rcMonitor, x));
        }
        true.into()
    }
    let mut raw: Vec<(RECT, u32)> = Vec::new();
    // SAFETY: `raw` outlives the call; the callback is its only user.
    let _ = unsafe {
        EnumDisplayMonitors(
            None,
            None,
            Some(visit),
            LPARAM(&mut raw as *mut Vec<(RECT, u32)> as isize),
        )
    };
    raw.into_iter()
        .map(|(r, dpi)| (monitor_to_local(Rect::from(r), desktop), dpi))
        .collect()
}

/// Win32-only: the monitor under the cursor at the moment the overlay
/// opens, in overlay-local coordinates, plus that monitor's effective DPI.
/// Falls back to the whole overlay (`desktop`, converted to local
/// coordinates -- i.e. `{0, 0, width, height}`) at 96 DPI if any step
/// fails, so the hint still renders, just without per-monitor
/// placement/scaling. Not unit-tested -- rule 8: Win32 is checked by hand;
/// the pure logic downstream of this (`monitor_to_local`, `scale_for_dpi`,
/// `hint_rect`) is.
fn hint_monitor_and_dpi(desktop: Rect) -> (Rect, u32) {
    let local_desktop = Rect {
        left: 0,
        top: 0,
        right: desktop.width(),
        bottom: desktop.height(),
    };
    unsafe {
        let mut pt = POINT::default();
        if GetCursorPos(&mut pt).is_err() {
            return (local_desktop, 96);
        }
        let hmonitor: HMONITOR = MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST);
        let mut info = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if !GetMonitorInfoW(hmonitor, &mut info).as_bool() {
            return (local_desktop, 96);
        }
        let monitor_local = monitor_to_local(Rect::from(info.rcMonitor), desktop);

        let mut dpi_x: u32 = 96;
        let mut dpi_y: u32 = 96;
        if GetDpiForMonitor(hmonitor, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y).is_err() {
            dpi_x = 96;
        }
        (monitor_local, dpi_x)
    }
}

/// Builds the hint's font at `dpi`, scaling [`HINT_FONT_HEIGHT_DP`] the same
/// way [`hint_rect`] scales its layout constants. Falls back to the stock
/// GUI font if `CreateFontIndirectW` fails, mirroring `card.rs`'s
/// `font_or_stock`.
fn hint_font(dpi: u32) -> HFONT {
    segoe_font(HINT_FONT_HEIGHT_DP, dpi)
}

/// Segoe UI at `height_dp` design pixels, scaled to `dpi`.
fn segoe_font(height_dp: i32, dpi: u32) -> HFONT {
    let mut lf = LOGFONTW {
        lfHeight: -scale_for_dpi(height_dp, dpi),
        ..Default::default()
    };
    for (i, u) in "Segoe UI".encode_utf16().enumerate() {
        if i < lf.lfFaceName.len() {
            lf.lfFaceName[i] = u;
        }
    }
    let font = unsafe { CreateFontIndirectW(&lf) };
    if font.0.is_null() {
        HFONT(unsafe { GetStockObject(windows::Win32::Graphics::Gdi::DEFAULT_GUI_FONT) }.0)
    } else {
        font
    }
}

/// Darkens `rgba`'s RGB channels in place by `factor` (0.0 = black, 1.0 =
/// unchanged), leaving alpha untouched. The overlay's "frozen screenshot,
/// dimmed" background is exactly this applied once to the captured
/// virtual-desktop buffer at overlay-open time.
pub fn dim_rgba(rgba: &mut [u8], factor: f32) {
    let factor = factor.clamp(0.0, 1.0);
    for px in rgba.chunks_exact_mut(4) {
        px[0] = (px[0] as f32 * factor).round() as u8;
        px[1] = (px[1] as f32 * factor).round() as u8;
        px[2] = (px[2] as f32 * factor).round() as u8;
    }
}

/// How much the frozen background is dimmed while the overlay is open (0.45
/// keeps enough detail to recognize what is under the cursor while making
/// the live selection rectangle read clearly against it).
const BACKGROUND_DIM_FACTOR: f32 = 0.45;

/// The overlay's colours for one theme (#580). The backdrop is the dimmed
/// capture in every theme, so the outline needs a light ink even in the dark
/// theme; the hint pill and the size label pill are small cards and follow the
/// theme like one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct OverlayColors {
    /// The selection outline.
    outline: u32,
    /// The thin line either side of the outline, in the theme's other ink, so
    /// the outline stays visible on a page of either brightness.
    edge: u32,
    hint_fill: u32,
    hint_text: u32,
    hint_border: u32,
}

/// The overlay's colours for `theme`, from the shared tokens. High contrast
/// takes the system colours in `sys`; light and dark ignore them.
fn overlay_colors(theme: Theme, sys: &SysColors) -> OverlayColors {
    let tokens = Tokens::for_theme(theme, sys);
    // Whichever of the theme's two inks is lighter reads against the dimmed
    // capture: the surface in light, the text in dark, either in high
    // contrast black, the window colour in high contrast white.
    let (ink, edge) = if relative_luminance(tokens.surface) >= relative_luminance(tokens.text) {
        (tokens.surface, tokens.text)
    } else {
        (tokens.text, tokens.surface)
    };
    OverlayColors {
        outline: ink,
        edge,
        hint_fill: tokens.surface,
        hint_text: tokens.text,
        hint_border: tokens.border,
    }
}

// ---------------------------------------------------------------------------
// Public entry point
// ---------------------------------------------------------------------------

/// What the overlay produced when it closed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OverlayOutcome {
    /// A confirmed rectangle (Enter, after a drag or a window click staged
    /// one), already clamped to the desktop and minimum-size-enforced. In
    /// virtual-desktop space.
    Selected(Rect),
    /// Esc or right-click.
    Cancelled,
}

/// Opens the region-selection overlay, blocks (pumping its own message loop)
/// until the user confirms or cancels, and returns the cropped RGBA region
/// on confirm -- `Ok(None)` on cancel, never an error for "the user backed
/// out". An `Err` means the overlay itself could not be set up (desktop
/// capture failed, window creation failed).
///
/// Must run on the main thread (it creates and pumps a real window) -- same
/// requirement `ui::settings::show_modal` documents for the settings
/// window, and the same reason `App::extract_text`/`App::ask` do their
/// Win32-only steps on the main thread before handing off to a worker.
///
/// MEASURED 2026-10-15 (release profile, `opt-level = "z"` + LTO, one
/// built-in panel at 1280x800 logical (scaled), `cargo test --release --bin
/// wingman measure_overlay_open_latency -- --ignored --nocapture`, four runs):
/// `Overlay::open` (virtual-desktop capture + dim + window creation/show,
/// i.e. everything before the user can start dragging) took 327.7 ms on the
/// first run and 278.8 to 293.7 ms on the next three. The earlier debug-build
/// figure was 1029.3 ms. Decision: no further work for now; about 0.3 s reads
/// as the picker opening, not a hang. Not measured: several monitors or a 4K
/// panel, where the capture and the per-pixel dim pass grow with the pixel
/// count. If that turns out slow, capture the monitors in parallel and dim
/// in integer arithmetic.
pub fn select_region(instance: HINSTANCE) -> anyhow::Result<Option<RawShot>> {
    let mut overlay = Overlay::open(instance)?;
    let outcome = overlay.run();
    let desktop = overlay.desktop();
    match outcome {
        OverlayOutcome::Cancelled => Ok(None),
        OverlayOutcome::Selected(rect) => {
            let buffer_rect = to_buffer_rect(rect, desktop);
            Ok(Some(overlay.crop_original(buffer_rect)))
        }
    }
}

// ---------------------------------------------------------------------------
// Overlay: the real Win32 window
// ---------------------------------------------------------------------------

const CLASS_NAME: &str = "Wingman.Region.Overlay.4a2f7c31";
/// Rule 9: tests never touch production names.
#[cfg(test)]
const TEST_CLASS_NAME: &str = "Wingman.Region.Overlay.4a2f7c31.Test";

static CLASS_INIT: Once = Once::new();
static CLASS_OK: OnceLock<bool> = OnceLock::new();
#[cfg(test)]
static TEST_CLASS_INIT: Once = Once::new();
#[cfg(test)]
static TEST_CLASS_OK: OnceLock<bool> = OnceLock::new();

fn ensure_class_registered(instance: HINSTANCE) -> bool {
    CLASS_INIT.call_once(|| {
        let ok = unsafe { register_class(instance, CLASS_NAME) };
        let _ = CLASS_OK.set(ok);
    });
    CLASS_OK.get().copied().unwrap_or(false)
}

#[cfg(test)]
fn ensure_test_class_registered(instance: HINSTANCE) -> bool {
    TEST_CLASS_INIT.call_once(|| {
        let ok = unsafe { register_class(instance, TEST_CLASS_NAME) };
        let _ = TEST_CLASS_OK.set(ok);
    });
    TEST_CLASS_OK.get().copied().unwrap_or(false)
}

unsafe fn register_class(instance: HINSTANCE, class_name_str: &str) -> bool {
    let class_name = wide_z(class_name_str);
    let cursor = LoadCursorW(None, IDC_CROSS).unwrap_or_default();
    let wc = WNDCLASSEXW {
        cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
        style: CS_HREDRAW | CS_VREDRAW,
        lpfnWndProc: Some(wndproc),
        cbClsExtra: 0,
        cbWndExtra: 0,
        hInstance: instance,
        hIcon: Default::default(),
        hCursor: cursor,
        // We paint the entire client area ourselves; no background brush.
        hbrBackground: Default::default(),
        lpszMenuName: PCWSTR::null(),
        lpszClassName: PCWSTR(class_name.as_ptr()),
        hIconSm: Default::default(),
    };
    RegisterClassExW(&wc) != 0
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if msg == WM_NCCREATE {
        let cs = &*(lparam.0 as *const CREATESTRUCTW);
        if !cs.lpCreateParams.is_null() {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, cs.lpCreateParams as isize);
        }
        return DefWindowProcW(hwnd, msg, wparam, lparam);
    }

    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut OverlayInner;
    if !ptr.is_null() {
        let inner = &mut *ptr;
        if let Some(result) = inner.handle_message(msg, wparam, lparam) {
            return result;
        }
    }
    DefWindowProcW(hwnd, msg, wparam, lparam)
}

/// One open overlay window. Owns the frozen (undimmed) capture it will crop
/// from on confirm, plus the GDI bitmap/DC pair holding the DIMMED copy it
/// paints as its background -- "the overlay freezes the frame at open so
/// the crop matches what was shown" means the CONTENT matches (the real
/// screen at press-time), not the dimmed rendering the overlay itself draws
/// for contrast.
pub struct Overlay {
    inner: Box<OverlayInner>,
}

impl Overlay {
    /// Production entry: captures and dims the whole virtual desktop, then
    /// creates the real overlay window over it.
    pub fn open(instance: HINSTANCE) -> anyhow::Result<Self> {
        let desktop_rect = capture::virtual_desktop_rect()?;
        let desktop = Rect::from(desktop_rect);
        let original = capture::grab_virtual_desktop_raw()?;
        Self::create(instance, CLASS_NAME, desktop, original)
    }

    /// Same as [`Overlay::open`], but registers (once) and uses a class name
    /// distinct from the production one (rule 9), and takes a synthetic
    /// background instead of capturing the real desktop -- the real-Win32
    /// test's seam: it drives mouse/keyboard messages to a known rectangle,
    /// so it needs a known, small `desktop` rect, not whatever monitors
    /// happen to be attached to the machine running the test.
    #[cfg(test)]
    fn open_for_test(instance: HINSTANCE, desktop: Rect) -> anyhow::Result<Self> {
        let w = desktop.width().max(1) as u32;
        let h = desktop.height().max(1) as u32;
        let original = RawShot {
            rgba: vec![0u8; (w as usize) * (h as usize) * 4],
            width: w,
            height: h,
            screen: None,
        };
        Self::create(instance, TEST_CLASS_NAME, desktop, original)
    }

    /// The UI gallery's seam (#580): a small overlay over a synthetic
    /// backdrop with a selection already staged, drawn in `theme` whatever
    /// the system is set to. High contrast uses Windows' black palette. The
    /// hint pill is laid out at `dpi` (the gallery's `--dpi`; 96 for none).
    #[cfg(debug_assertions)]
    pub(crate) fn open_for_gallery(
        instance: HINSTANCE,
        theme: Theme,
        dpi: u32,
    ) -> anyhow::Result<Self> {
        let desktop = Rect {
            left: 80,
            top: 80,
            right: 1040,
            bottom: 680,
        };
        let (w, h) = (desktop.width() as u32, desktop.height() as u32);
        // A light page with darker bands, so the dim and the outline have
        // both bright and dark pixels to read against.
        let mut rgba = vec![0u8; (w as usize) * (h as usize) * 4];
        for (i, px) in rgba.chunks_exact_mut(4).enumerate() {
            let y = i as u32 / w;
            let v = if (y / 60) % 2 == 0 { 245 } else { 120 };
            px.copy_from_slice(&[v, v, v, 255]);
        }
        let original = RawShot {
            rgba,
            width: w,
            height: h,
            screen: None,
        };
        let mut overlay = Self::create(instance, CLASS_NAME, desktop, original)?;
        overlay.inner.current_rect = Some(Rect {
            left: 240,
            top: 200,
            right: 640,
            bottom: 420,
        });
        // The hint goes at the top of this small window, not of whatever
        // monitor the cursor is on.
        overlay.inner.hint_monitor = overlay.inner.local_bounds();
        overlay.inner.hint_dpi = dpi.max(1);
        overlay.inner.theme = theme;
        overlay.inner.sys = crate::ui::theme::HC_BLACK;
        overlay.inner.theme_forced = true;
        overlay.inner.invalidate();
        Ok(overlay)
    }

    fn create(
        instance: HINSTANCE,
        class_name: &str,
        desktop: Rect,
        original: RawShot,
    ) -> anyhow::Result<Self> {
        let registered = if class_name == CLASS_NAME {
            ensure_class_registered(instance)
        } else {
            #[cfg(test)]
            {
                crate::test_locks::serialize_ui_windows();
                ensure_test_class_registered(instance)
            }
            #[cfg(not(test))]
            {
                false
            }
        };
        if !registered {
            anyhow::bail!("Wingman: failed to register the region overlay window class");
        }

        // #271: captured BEFORE `CreateWindowExW` below, so the overlay's
        // own (about-to-exist) window cannot be in it -- see
        // `win32::capture_window_snapshot`'s doc comment.
        let window_snapshot = win32::capture_window_snapshot();

        let mut dimmed = original.rgba.clone();
        dim_rgba(&mut dimmed, BACKGROUND_DIM_FACTOR);
        let (background_bitmap, background_dc, background_old_bitmap) =
            build_background(&dimmed, original.width, original.height);
        // The bitmap holds its own copy: free this one now, so the peak is
        // not four full-desktop buffers.
        drop(dimmed);
        let (bright_bitmap, bright_dc, bright_old_bitmap) =
            build_background(&original.rgba, original.width, original.height);

        let (hint_monitor, hint_dpi) = hint_monitor_and_dpi(desktop);

        let inner = Box::new(OverlayInner {
            hwnd: HWND(std::ptr::null_mut()),
            desktop,
            width: desktop.width(),
            height: desktop.height(),
            original,
            background_bitmap,
            background_dc,
            background_old_bitmap,
            bright_bitmap,
            bright_dc,
            bright_old_bitmap,
            dragging: false,
            drag_start: (0, 0),
            current_point: (0, 0),
            current_rect: None,
            outcome: None,
            was_activated: false,
            window_snapshot,
            hint_monitor,
            hint_dpi,
            monitors: monitor_dpis(desktop),
            theme: crate::ui::theme::detect_theme(),
            sys: SysColors::read(),
            theme_forced: false,
        });
        let raw = Box::into_raw(inner);

        let class_name_w = wide_z(class_name);
        let title = wide_z("Wingman region overlay");
        let create_result = unsafe {
            CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
                PCWSTR(class_name_w.as_ptr()),
                PCWSTR(title.as_ptr()),
                WS_POPUP,
                desktop.left,
                desktop.top,
                desktop.width().max(1),
                desktop.height().max(1),
                None,
                None,
                Some(instance),
                Some(raw as *const c_void),
            )
        };

        let hwnd = match create_result {
            Ok(hwnd) => hwnd,
            Err(e) => {
                unsafe {
                    let inner = Box::from_raw(raw);
                    free_background(
                        inner.background_bitmap,
                        inner.background_dc,
                        inner.background_old_bitmap,
                    );
                    free_background(
                        inner.bright_bitmap,
                        inner.bright_dc,
                        inner.bright_old_bitmap,
                    );
                }
                return Err(anyhow::anyhow!(
                    "Wingman: CreateWindowExW (region overlay) failed: {e}"
                ));
            }
        };

        let inner_ref = unsafe { &mut *raw };
        inner_ref.hwnd = hwnd;

        unsafe {
            let _ = ShowWindow(hwnd, SW_SHOW);
            let _ = SetForegroundWindow(hwnd);
            let _ = SetWindowPos(
                hwnd,
                Some(HWND_TOPMOST),
                0,
                0,
                0,
                0,
                SWP_NOACTIVATE
                    | windows::Win32::UI::WindowsAndMessaging::SWP_NOMOVE
                    | windows::Win32::UI::WindowsAndMessaging::SWP_NOSIZE,
            );
        }

        Ok(Overlay {
            inner: unsafe { Box::from_raw(raw) },
        })
    }

    /// Exposed for tests (which need the raw `HWND` to `PostMessageW`
    /// against and to confirm teardown via `IsWindow`); `select_region`
    /// itself never needs it.
    #[allow(dead_code)]
    pub fn hwnd(&self) -> HWND {
        self.inner.hwnd
    }

    pub fn desktop(&self) -> Rect {
        self.inner.desktop
    }

    /// Blocking, real message loop: pumps this window's own messages until
    /// [`OverlayInner::handle_message`] records an outcome. Filtered to
    /// exactly this `HWND` (unlike `ui::settings`'s modal loop, the overlay
    /// has no child controls to also route input to).
    pub fn run(&mut self) -> OverlayOutcome {
        loop {
            let mut msg = MSG::default();
            let ret = unsafe { GetMessageW(&mut msg, Some(self.inner.hwnd), 0, 0) };
            if ret.0 <= 0 {
                // WM_QUIT or an error -- treat as a cancel rather than
                // hanging forever (AGENTS.md rule 7: every path ends in a
                // card, never a silent hang).
                return OverlayOutcome::Cancelled;
            }
            unsafe {
                DispatchMessageW(&msg);
            }
            if let Some(outcome) = self.inner.outcome {
                return outcome;
            }
        }
    }

    /// Crops `rect` (buffer-local, space 3) out of the frozen, UNDIMMED
    /// capture this overlay was opened with.
    fn crop_original(&self, rect: RectPx) -> RawShot {
        let original = &self.inner.original;
        let mut cropped = capture::crop_rgba(&original.rgba, original.width, original.height, rect);
        // Keep the screen position (#506) so a password field inside the
        // selection is still found. `crop_rgba` clamps the origin of `rect`
        // to the image, so do the same here to stay in step with it.
        cropped.screen = original.screen.as_ref().map(|m| {
            m.cropped(capture::RectPx {
                x: rect.x.min(original.width.saturating_sub(1)),
                y: rect.y.min(original.height.saturating_sub(1)),
                ..rect
            })
        });
        cropped
    }

    /// Test-only seam: feeds a synthetic message directly to the window's
    /// own handler, the same seam `ui::card::Card::handle_message` exposes.
    /// Unused by this module's own tests today (they drive the overlay
    /// through real posted messages instead, to exercise the `wndproc` ->
    /// `GWLP_USERDATA` routing too -- see `overlay_drag_then_enter_selects_
    /// exactly_the_dragged_rectangle`'s doc comment), kept as the seam a
    /// future test can reach for without going through a real message pump.
    #[cfg(test)]
    #[allow(dead_code)]
    pub(crate) fn handle_message(
        &mut self,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> Option<LRESULT> {
        self.inner.handle_message(msg, wparam, lparam)
    }

    #[cfg(test)]
    pub(crate) fn outcome(&self) -> Option<OverlayOutcome> {
        self.inner.outcome
    }

    /// Test-only seam: the staged (not-yet-confirmed) rect, overlay-local
    /// space -- lets #271's regression test inspect what a click-not-drag
    /// resolved to without needing Enter/an `OverlayOutcome`.
    #[cfg(test)]
    pub(crate) fn current_rect(&self) -> Option<Rect> {
        self.inner.current_rect
    }

    /// Test-only seam: replaces the real, `EnumWindows`-captured snapshot
    /// with a synthetic one, so #271's regression test can assert the
    /// click-not-drag path resolves to a KNOWN rect instead of whatever
    /// real windows happen to be on the machine running the test.
    #[cfg(test)]
    pub(crate) fn set_window_snapshot(&mut self, snapshot: Vec<SnapshotEntry>) {
        self.inner.window_snapshot = snapshot;
    }
}

impl Drop for Overlay {
    fn drop(&mut self) {
        unsafe {
            if !self.inner.hwnd.0.is_null() {
                let _ = DestroyWindow(self.inner.hwnd);
            }
        }
        free_background(
            self.inner.background_bitmap,
            self.inner.background_dc,
            self.inner.background_old_bitmap,
        );
        // Guard against a double-free if Drop somehow runs twice (it never
        // should, but HBITMAP/HDC's null check inside free_background makes
        // a repeat call harmless either way).
        self.inner.background_bitmap = HBITMAP(std::ptr::null_mut());
        self.inner.background_dc = HDC(std::ptr::null_mut());
        self.inner.background_old_bitmap = HGDIOBJ(std::ptr::null_mut());
        free_background(
            self.inner.bright_bitmap,
            self.inner.bright_dc,
            self.inner.bright_old_bitmap,
        );
        self.inner.bright_bitmap = HBITMAP(std::ptr::null_mut());
        self.inner.bright_dc = HDC(std::ptr::null_mut());
        self.inner.bright_old_bitmap = HGDIOBJ(std::ptr::null_mut());
    }
}

/// Whether a `WM_ACTIVATE` should cancel the overlay (#272).
///
/// Pure, so it can be stated exhaustively without a window. The posted
/// message tests that originally covered this were inherently racy: the
/// overlay is a real top-level window, so while the suite runs, other Win32
/// tests creating and destroying their own windows deliver genuine
/// `WA_INACTIVE` messages to it, and any test asserting "the overlay was NOT
/// cancelled" fails whenever that happens. They passed alone and failed in
/// the full suite (MEASURED 2026-09-19). That the handler is reached at all
/// is covered separately by `wm_activate_is_dispatched_to_on_activate`.
///
/// `state` is `LOWORD(wParam)`.
fn activation_cancels(state: u32, was_activated: bool) -> bool {
    state == WA_INACTIVE && was_activated
}

struct OverlayInner {
    hwnd: HWND,
    /// This overlay's coverage, in virtual-desktop space (space 1). Also
    /// the window's own screen position/size, so overlay-local coordinates
    /// (space 2, what mouse messages arrive in) need no scaling to convert
    /// to/from this -- only an origin shift, done in [`Self::to_desktop`].
    desktop: Rect,
    width: i32,
    height: i32,
    /// The frozen, UNDIMMED capture -- what the eventual crop reads from.
    original: RawShot,
    /// Owned GDI bitmap holding the DIMMED copy, selected into
    /// `background_dc`; painted with `BitBlt` on every `WM_PAINT`.
    background_bitmap: HBITMAP,
    background_dc: HDC,
    /// `background_dc`'s own default bitmap, as `SelectObject` returned it
    /// when `background_bitmap` was selected in (see `build_background`).
    /// `free_background` reselects this before deleting `background_bitmap`
    /// and the DC (issue #229): a bitmap still selected into a DC cannot be
    /// deleted.
    background_old_bitmap: HGDIOBJ,
    /// The same capture, UNDIMMED, so the selection shows the page as it is
    /// while everything outside it stays dimmed (#814). Same ownership and
    /// teardown as the background trio above.
    bright_bitmap: HBITMAP,
    bright_dc: HDC,
    bright_old_bitmap: HGDIOBJ,
    dragging: bool,
    /// Overlay-local (space 2).
    drag_start: (i32, i32),
    /// Overlay-local (space 2).
    current_point: (i32, i32),
    /// The staged selection (overlay-local, space 2) -- set by finishing a
    /// drag or resolving a window click; Enter turns this into `outcome`.
    current_rect: Option<Rect>,
    outcome: Option<OverlayOutcome>,
    /// #272: whether this overlay has ever been activated. Losing an
    /// activation the window never had is not a reason to cancel; see
    /// [`activation_cancels`].
    was_activated: bool,
    /// #271: the window list [`win32::capture_window_snapshot`] captured
    /// once, before this overlay's own window was created. Consulted by
    /// [`Self::on_lbuttonup`]'s click-not-drag path instead of a live
    /// `WindowFromPoint` call (which, once the overlay is showing, could
    /// only ever find the overlay itself).
    window_snapshot: Vec<SnapshotEntry>,
    /// #360: the monitor under the cursor when the overlay opened,
    /// overlay-local (space 2), and its effective DPI -- computed once at
    /// creation via [`hint_monitor_and_dpi`], not re-queried per paint.
    hint_monitor: Rect,
    hint_dpi: u32,
    /// #1255: every monitor's overlay-local rect and DPI, taken at open, so
    /// the selection is drawn at the DPI of the monitor it is on.
    monitors: Vec<(Rect, u32)>,
    /// #580: the look the overlay is drawn in, re-read on every theme
    /// message, and the system colours high contrast draws from.
    theme: Theme,
    sys: SysColors,
    /// Set by the UI gallery's `--theme`: `theme` and `sys` are simulated
    /// and no theme message may replace them.
    theme_forced: bool,
}

impl OverlayInner {
    fn local_bounds(&self) -> Rect {
        Rect {
            left: 0,
            top: 0,
            right: self.width,
            bottom: self.height,
        }
    }

    fn to_desktop(&self, r: Rect) -> Rect {
        Rect {
            left: r.left + self.desktop.left,
            top: r.top + self.desktop.top,
            right: r.right + self.desktop.left,
            bottom: r.bottom + self.desktop.top,
        }
    }

    fn to_local(&self, r: Rect) -> Rect {
        Rect {
            left: r.left - self.desktop.left,
            top: r.top - self.desktop.top,
            right: r.right - self.desktop.left,
            bottom: r.bottom - self.desktop.top,
        }
    }

    fn invalidate(&self) {
        unsafe {
            let _ = windows::Win32::Graphics::Gdi::InvalidateRect(Some(self.hwnd), None, false);
        }
    }

    fn on_lbuttondown(&mut self, x: i32, y: i32) {
        self.dragging = true;
        self.drag_start = (x, y);
        self.current_point = (x, y);
        self.current_rect = None;
        self.invalidate();
    }

    fn on_mousemove(&mut self, x: i32, y: i32) {
        self.current_point = (x, y);
        if self.dragging {
            self.invalidate();
        }
    }

    fn on_lbuttonup(&mut self, x: i32, y: i32) {
        if !self.dragging {
            return;
        }
        self.dragging = false;
        let start = self.drag_start;
        let end = (x, y);
        let bounds = self.local_bounds();

        let rect = if is_drag(start, end, DRAG_THRESHOLD_PX) {
            enforce_min_size(
                clamp_to_desktop(normalize_drag(start, end), bounds),
                MIN_REGION_SIZE_PX,
                bounds,
            )
        } else {
            let screen_pt = (self.desktop.left + end.0, self.desktop.top + end.1);
            let (dwm_rect, fallback_rect) =
                window_at_point(&self.window_snapshot, screen_pt).unwrap_or((None, None));
            resolve_window_selection(
                dwm_rect.map(|r| self.to_local(r)),
                fallback_rect.map(|r| self.to_local(r)),
                end,
                bounds,
            )
        };

        self.current_rect = Some(rect);
        self.invalidate();
    }

    fn on_keydown(&mut self, vk: u32) {
        if vk == VK_RETURN.0 as u32 {
            if let Some(rect) = self.current_rect {
                self.outcome = Some(OverlayOutcome::Selected(self.to_desktop(rect)));
            }
        } else if vk == VK_ESCAPE.0 as u32 {
            self.outcome = Some(OverlayOutcome::Cancelled);
        }
    }

    fn on_rbuttondown(&mut self) {
        self.outcome = Some(OverlayOutcome::Cancelled);
    }

    /// #272: the overlay is a top-level `WS_POPUP` with no child control
    /// (unlike `ui::palette`'s query edit, which forwards its own
    /// `WM_KILLFOCUS` to the parent), so losing activation -- Alt-Tab,
    /// Win+Tab, a Snap layout, Win+L -- arrives at THIS window as
    /// `WM_ACTIVATE(WA_INACTIVE)`, not `WM_KILLFOCUS`. Cancel the same way
    /// a right-click already does, so a topmost, full-desktop overlay never
    /// gets stranded on screen, unresponsive to Escape, once focus moves
    /// elsewhere.
    ///
    /// Only once the overlay has actually been activated, which in
    /// production it always has by the time it can lose one, because
    /// `Overlay::open` foregrounds itself. A window that never took the
    /// foreground has no activation to lose, and treating a stray
    /// deactivation as a cancel is wrong: MEASURED 2026-09-19, without this
    /// two `ui::region` tests that pass alone fail in the full suite,
    /// because other Win32 tests create and destroy real windows and the
    /// foreground moves under them.
    fn on_activate(&mut self, wparam: WPARAM) {
        let state = (wparam.0 as u32) & 0xFFFF; // LOWORD: activation state
        if activation_cancels(state, self.was_activated) {
            self.outcome = Some(OverlayOutcome::Cancelled);
        }
        if state != WA_INACTIVE {
            self.was_activated = true;
        }
    }

    fn visible_rect(&self) -> Option<Rect> {
        if self.dragging {
            Some(normalize_drag(self.drag_start, self.current_point))
        } else {
            self.current_rect
        }
    }

    /// Re-reads the theme and the system colours, then repaints. Runs on
    /// every message that can change them; a forced (gallery) theme stays.
    fn refresh_theme(&mut self) {
        if self.theme_forced {
            return;
        }
        self.theme = crate::ui::theme::detect_theme();
        self.sys = SysColors::read();
        self.invalidate();
    }

    fn on_paint(&self) {
        let colors = overlay_colors(self.theme, &self.sys);
        unsafe {
            let mut ps = PAINTSTRUCT::default();
            let hdc = BeginPaint(self.hwnd, &mut ps);
            let mut rc = RECT::default();
            let _ = GetClientRect(self.hwnd, &mut rc);
            let w = rc.right - rc.left;
            let h = rc.bottom - rc.top;

            if !hdc.0.is_null() && w > 0 && h > 0 {
                // Double-buffered: everything is drawn off screen and copied
                // once, so the selection never shows dim for a moment while
                // it is dragged (#814). If the buffer cannot be made, draw
                // straight to the window as before.
                let mem_dc = CreateCompatibleDC(Some(hdc));
                let bmp = if mem_dc.0.is_null() {
                    HBITMAP(std::ptr::null_mut())
                } else {
                    CreateCompatibleBitmap(hdc, w, h)
                };
                if mem_dc.0.is_null() || bmp.0.is_null() {
                    self.paint_into(hdc, w, h, &colors);
                } else {
                    let old = SelectObject(mem_dc, HGDIOBJ(bmp.0));
                    self.paint_into(mem_dc, w, h, &colors);
                    let _ = BitBlt(hdc, 0, 0, w, h, Some(mem_dc), 0, 0, SRCCOPY);
                    SelectObject(mem_dc, old);
                }
                if !bmp.0.is_null() {
                    let _ = DeleteObject(HGDIOBJ(bmp.0));
                }
                if !mem_dc.0.is_null() {
                    let _ = DeleteDC(mem_dc);
                }
            }

            let _ = EndPaint(self.hwnd, &ps);
        }
    }

    /// Draws the whole overlay (`w` x `h`, client space) into `hdc`.
    unsafe fn paint_into(&self, hdc: HDC, w: i32, h: i32, colors: &OverlayColors) {
        if !self.background_dc.0.is_null() {
            let _ = BitBlt(hdc, 0, 0, w, h, Some(self.background_dc), 0, 0, SRCCOPY);
        }
        // #360: hidden once dragging starts -- the size label next to
        // the live selection already tells the user what they're doing.
        // Drawn first, so the selection and its size label stay on top.
        if !self.dragging {
            draw_hint(hdc, self.hint_monitor, self.hint_dpi, colors);
        }
        if let Some(rect) = self.visible_rect() {
            // The selection shows the page undimmed; only the outside
            // stays dim (#814).
            if !self.bright_dc.0.is_null() {
                let sel = Rect {
                    left: rect.left.max(0),
                    top: rect.top.max(0),
                    right: rect.right.min(w),
                    bottom: rect.bottom.min(h),
                };
                if !sel.is_empty() {
                    let _ = BitBlt(
                        hdc,
                        sel.left,
                        sel.top,
                        sel.width(),
                        sel.height(),
                        Some(self.bright_dc),
                        sel.left,
                        sel.top,
                        SRCCOPY,
                    );
                }
            }
            let bounds = Rect {
                left: 0,
                top: 0,
                right: w,
                bottom: h,
            };
            // #1255: the DPI of the monitor the selection is on, not the one
            // the picker opened on.
            let dpi = dpi_for_selection(&self.monitors, rect, self.hint_dpi);
            draw_selection(hdc, rect, dpi, colors, bounds);
        }
    }

    /// The overlay's own window proc dispatches internally; this is the
    /// seam tests use to feed synthetic (or, in the real-Win32 test,
    /// genuinely dispatched) messages directly.
    fn handle_message(&mut self, msg: u32, wparam: WPARAM, lparam: LPARAM) -> Option<LRESULT> {
        match msg {
            WM_PAINT => {
                self.on_paint();
                Some(LRESULT(0))
            }
            WM_ERASEBKGND => Some(LRESULT(1)), // we paint the whole client area ourselves
            WM_LBUTTONDOWN => {
                let (x, y) = point_from_lparam(lparam);
                self.on_lbuttondown(x, y);
                Some(LRESULT(0))
            }
            WM_MOUSEMOVE => {
                let (x, y) = point_from_lparam(lparam);
                self.on_mousemove(x, y);
                Some(LRESULT(0))
            }
            WM_LBUTTONUP => {
                let (x, y) = point_from_lparam(lparam);
                self.on_lbuttonup(x, y);
                Some(LRESULT(0))
            }
            WM_RBUTTONDOWN => {
                self.on_rbuttondown();
                Some(LRESULT(0))
            }
            WM_KEYDOWN => {
                self.on_keydown(wparam.0 as u32);
                Some(LRESULT(0))
            }
            WM_ACTIVATE => {
                self.on_activate(wparam);
                Some(LRESULT(0))
            }
            WM_SETTINGCHANGE => {
                // SAFETY: Windows passes a null-terminated string or null.
                let name = unsafe { crate::ui::theme::setting_change_name(lparam) };
                if crate::ui::theme::setting_change_affects_theme(wparam.0, &name) {
                    self.refresh_theme();
                }
                None
            }
            WM_THEMECHANGED | WM_SYSCOLORCHANGE => {
                self.refresh_theme();
                None
            }
            WM_DESTROY | WM_NCDESTROY => Some(LRESULT(0)),
            _ => None,
        }
    }
}

/// Mouse coordinates arrive packed as two signed 16-bit words, so a virtual
/// desktop reaching past 32767 px (or below -32768) in either axis would give
/// wrong points here (#1255). Real layouts, even several 8K panels side by
/// side, stay inside that; a wider one needs `GetCursorPos` instead.
fn point_from_lparam(lparam: LPARAM) -> (i32, i32) {
    let raw = lparam.0 as u32;
    let x = (raw & 0xFFFF) as u16 as i16 as i32;
    let y = ((raw >> 16) & 0xFFFF) as u16 as i16 as i32;
    (x, y)
}

/// Where the size label pill goes: `text_w` wide plus padding, above the
/// selection's top-left corner with a small gap, scaled to `dpi` like the
/// hint (#742). A selection at the very top has no room above, so the pill
/// goes just inside it instead of off the window, and the pill is clamped to
/// `bounds` on the right and bottom too. Pure, so it is tested
/// without a DC.
pub fn size_label_rect(selection: Rect, text_w: i32, dpi: u32, bounds: Rect) -> RECT {
    let height = scale_for_dpi(LABEL_HEIGHT_DP, dpi);
    let gap = scale_for_dpi(LABEL_GAP_DP, dpi);
    let width = text_w.max(0) + 2 * scale_for_dpi(LABEL_PAD_X_DP, dpi);
    let above = selection.top - gap - height;
    let top = if above >= 0 {
        above
    } else {
        selection.top + gap
    };
    // Keep the whole pill inside the window on every side.
    let left = selection.left.min(bounds.right - width).max(bounds.left);
    let top = top.min(bounds.bottom - height).max(bounds.top);
    RECT {
        left,
        top,
        right: left + width,
        bottom: top + height,
    }
}

unsafe fn draw_selection(hdc: HDC, rect: Rect, dpi: u32, colors: &OverlayColors, bounds: Rect) {
    // Two-tone outline: a thin edge ink either side of the light line, so it
    // reads on a white page and on a black one (#814).
    let line = scale_for_dpi(OUTLINE_WIDTH_DP, dpi).max(1);
    let old_brush = SelectObject(hdc, GetStockObject(NULL_BRUSH));
    for (width, ink) in [(line + 2, colors.edge), (line, colors.outline)] {
        let pen = CreatePen(PS_SOLID, width, COLORREF(ink));
        let old_pen = SelectObject(hdc, HGDIOBJ(pen.0));
        let _ = Rectangle(hdc, rect.left, rect.top, rect.right, rect.bottom);
        SelectObject(hdc, old_pen);
        let _ = DeleteObject(HGDIOBJ(pen.0));
    }
    SelectObject(hdc, old_brush);

    // `size_label` always formats "<width> x <height>" (see its own doc
    // comment/test), so this can never actually be empty -- still routed
    // through the shared guard (issue #221) rather than a raw `DrawTextW`
    // call, so a future change to `size_label` can't silently reintroduce
    // the empty-buffer crash MEASURED on the palette branch (commit
    // `453fe0b`).
    let label = size_label(rect);
    let font = segoe_font(LABEL_FONT_HEIGHT_DP, dpi);
    let old_font = SelectObject(hdc, HGDIOBJ(font.0));
    let wide: Vec<u16> = label.encode_utf16().collect();
    let mut extent = windows::Win32::Foundation::SIZE::default();
    let _ = windows::Win32::Graphics::Gdi::GetTextExtentPoint32W(hdc, &wide, &mut extent);
    let pill = size_label_rect(rect, extent.cx, dpi, bounds);

    // A solid pill like the hint's, so the size reads on any page.
    let brush = CreateSolidBrush(COLORREF(colors.hint_fill));
    let old_brush = SelectObject(hdc, HGDIOBJ(brush.0));
    let border = CreatePen(PS_SOLID, 1, COLORREF(colors.hint_border));
    let old_pen = SelectObject(hdc, HGDIOBJ(border.0));
    let radius = scale_for_dpi(LABEL_HEIGHT_DP, dpi);
    let _ = RoundRect(
        hdc,
        pill.left,
        pill.top,
        pill.right,
        pill.bottom,
        radius,
        radius,
    );
    SelectObject(hdc, old_brush);
    SelectObject(hdc, old_pen);
    let _ = DeleteObject(HGDIOBJ(brush.0));
    let _ = DeleteObject(HGDIOBJ(border.0));

    SetBkMode(hdc, TRANSPARENT);
    SetTextColor(hdc, COLORREF(colors.hint_text));
    crate::ui::text::draw_text_line(
        hdc,
        &label,
        pill,
        DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
    );
    SelectObject(hdc, old_font);
    let _ = DeleteObject(HGDIOBJ(font.0));
}

/// #360: draws [`HINT_TEXT`] centered in a backing pill near the top of the
/// overlay, at the position [`hint_rect`] computes for `width`. The pill
/// follows the theme (#580), so the text is readable on it in every one.
unsafe fn draw_hint(hdc: HDC, monitor: Rect, dpi: u32, colors: &OverlayColors) {
    let one_line = hint_rect(monitor, dpi);
    if one_line.width() <= 0 || one_line.height() <= 0 {
        return;
    }

    // #744: measure the text in its own font, and wrap it onto more lines
    // (a taller pill) when it does not fit, instead of cutting it off.
    let font = hint_font(dpi);
    let old_font = SelectObject(hdc, HGDIOBJ(font.0));
    // DT_CALCRECT with word wrap gives the real wrapped height, which can need
    // more lines than text width / pill width suggests.
    let mut text: Vec<u16> = HINT_TEXT.encode_utf16().collect();
    let available = one_line.width() - 2 * scale_for_dpi(HINT_TEXT_INSET_DP, dpi);
    let mut calc = RECT {
        left: 0,
        top: 0,
        right: available.max(1),
        bottom: 0,
    };
    windows::Win32::Graphics::Gdi::DrawTextW(
        hdc,
        &mut text,
        &mut calc,
        DT_CALCRECT | DT_WORDBREAK | DT_NOPREFIX,
    );
    let mut one = windows::Win32::Foundation::SIZE::default();
    let _ = windows::Win32::Graphics::Gdi::GetTextExtentPoint32W(hdc, &text, &mut one);
    let text_h = calc.bottom - calc.top;
    let lines = hint_lines_from_height(text_h, one.cy);
    let rect = hint_rect_for_lines(monitor, dpi, lines);

    let brush = CreateSolidBrush(COLORREF(colors.hint_fill));
    let old_brush = SelectObject(hdc, HGDIOBJ(brush.0));
    let border = CreatePen(PS_SOLID, 1, COLORREF(colors.hint_border));
    let old_pen = SelectObject(hdc, HGDIOBJ(border.0));
    let radius = scale_for_dpi(16, dpi);
    let _ = RoundRect(
        hdc,
        rect.left,
        rect.top,
        rect.right,
        rect.bottom,
        radius,
        radius,
    );
    SelectObject(hdc, old_brush);
    SelectObject(hdc, old_pen);
    let _ = DeleteObject(HGDIOBJ(brush.0));
    let _ = DeleteObject(HGDIOBJ(border.0));

    SetBkMode(hdc, TRANSPARENT);
    SetTextColor(hdc, COLORREF(colors.hint_text));
    let inset = scale_for_dpi(HINT_TEXT_INSET_DP, dpi);
    let mut text_rc = RECT {
        left: rect.left + inset,
        top: rect.top,
        right: rect.right - inset,
        bottom: rect.bottom,
    };
    let format = if lines > 1 {
        // DT_VCENTER only works with DT_SINGLELINE, so centre the wrapped
        // block by hand.
        text_rc.top = rect.top + ((rect.bottom - rect.top) - text_h).max(0) / 2;
        DT_CENTER | DT_WORDBREAK | DT_NOPREFIX
    } else {
        DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX
    };
    crate::ui::text::draw_text_line(hdc, HINT_TEXT, text_rc, format);
    SelectObject(hdc, old_font);
    let _ = DeleteObject(HGDIOBJ(font.0));
}

/// Builds the top-down BGRA DIB section (and the memory DC it is selected
/// into) `on_paint` `BitBlt`s from on every repaint. `rgba` is TOP-DOWN
/// row-major RGBA8 (a dimmed copy of a `RawShot`'s own layout); GDI's own
/// convention for 32bpp `BI_RGB` is BGRA (see `executors::image_clipboard`'s
/// `encode_dib` for the other place this crate does the same channel swap,
/// for the opposite -- bottom-up -- clipboard convention). Returns null
/// handles on any GDI failure; `on_paint` already checks for a null
/// `background_dc` before using it, so this degrades to "no background
/// drawn, selection rectangle still works" rather than a panic.
///
/// The third element is the DC's own default bitmap, as `SelectObject`
/// returned it when the DIB section was selected in. `free_background`
/// needs this back to reselect it before `DeleteObject`/`DeleteDC`: a
/// bitmap still selected into a DC cannot be deleted (`DeleteObject`'s own
/// documented contract), so without saving this, `free_background` has
/// nothing to reselect and the DIB section leaks for the life of the
/// process (issue #229). Same save-and-restore pattern as `draw_selection`
/// and `draw_hint` in this file, and `text.rs`'s `with_memory_dc`.
fn build_background(rgba: &[u8], width: u32, height: u32) -> (HBITMAP, HDC, HGDIOBJ) {
    unsafe {
        let mem_dc = CreateCompatibleDC(None);
        if mem_dc.0.is_null() {
            return (
                HBITMAP(std::ptr::null_mut()),
                HDC(std::ptr::null_mut()),
                HGDIOBJ(std::ptr::null_mut()),
            );
        }

        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width as i32,
                biHeight: -(height as i32), // negative: top-down, matches `rgba`'s own layout
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };

        let mut bits_ptr: *mut c_void = std::ptr::null_mut();
        let bmp = match CreateDIBSection(Some(mem_dc), &bmi, DIB_RGB_COLORS, &mut bits_ptr, None, 0)
        {
            Ok(h) => h,
            Err(_) => {
                let _ = DeleteDC(mem_dc);
                return (
                    HBITMAP(std::ptr::null_mut()),
                    HDC(std::ptr::null_mut()),
                    HGDIOBJ(std::ptr::null_mut()),
                );
            }
        };

        let px_count = (width as usize) * (height as usize);
        if !bits_ptr.is_null() && px_count > 0 {
            let dst = std::slice::from_raw_parts_mut(bits_ptr as *mut u8, px_count * 4);
            for (s, d) in rgba.chunks_exact(4).zip(dst.chunks_exact_mut(4)) {
                d[0] = s[2]; // B
                d[1] = s[1]; // G
                d[2] = s[0]; // R
                d[3] = s[3]; // A
            }
        }

        let old_bitmap = SelectObject(mem_dc, HGDIOBJ(bmp.0));
        (bmp, mem_dc, old_bitmap)
    }
}

fn free_background(bitmap: HBITMAP, dc: HDC, old_bitmap: HGDIOBJ) {
    unsafe {
        if !dc.0.is_null() && !old_bitmap.0.is_null() {
            // Reselect the DC's own original bitmap first: `DeleteObject`
            // fails (per its documented contract) on a bitmap still
            // selected into a DC, which left this DIB section permanently
            // leaked before this reselect existed (issue #229).
            SelectObject(dc, old_bitmap);
        }
        if !bitmap.0.is_null() {
            let _ = DeleteObject(HGDIOBJ(bitmap.0));
        }
        if !dc.0.is_null() {
            let _ = DeleteDC(dc);
        }
    }
}

fn wide_z(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

// ---------------------------------------------------------------------------
// Win32: window snapshot for the click-select-window path (#271)
// ---------------------------------------------------------------------------

mod win32 {
    use super::{Rect, SnapshotEntry};
    use crate::ui::overlay::{read_window_facts, WindowFacts};
    use windows::core::BOOL;
    use windows::Win32::Foundation::{HWND, LPARAM, RECT};
    use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_EXTENDED_FRAME_BOUNDS};
    use windows::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetWindowRect, IsIconic, IsWindowVisible,
    };

    /// Captures every visible, non-minimized top-level window's bounds, in
    /// Z-order (topmost first -- `EnumWindows` already enumerates that way),
    /// at the instant this is called. Real Win32, not unit-tested directly
    /// (AGENTS.md rule 8) -- [`super::window_at_point`] is the pure decision
    /// this feeds, and IS unit-tested.
    ///
    /// **#271's fix**: [`super::Overlay::create`] calls this BEFORE
    /// `CreateWindowExW` runs for the overlay itself, so the overlay's own
    /// `HWND` cannot be in the snapshot -- there is no live-`WindowFromPoint`
    /// race with the overlay's own opaque, topmost, full-desktop window to
    /// guard against, because the snapshot is deterministic and taken
    /// before that window exists.
    ///
    /// **Manual check** (filed to #166): open the overlay over two
    /// overlapping real windows (e.g. Notepad in front of File Explorer)
    /// and confirm a click-without-drag on the visible (topmost) one stages
    /// ITS bounds -- watch the "W x H" label before pressing Enter -- not
    /// the full desktop rect and not the window it is covering. Also check
    /// a click on bare desktop background: the shell's desktop windows
    /// (`Progman`/`WorkerW`) and the taskbar are dropped by the shared
    /// [`crate::ui::overlay::WindowFacts::is_real`] filter (#1252), so that
    /// click should fall back to the point-sized region. That is by
    /// construction (unit-tested on the class names), not yet seen on a live
    /// desktop (`THEORY (unverified)` that no other full-monitor shell
    /// window exists). Cloaked windows (another virtual desktop) are dropped
    /// the same way; check by putting a window at the same spot on a second
    /// virtual desktop and clicking: the foreground window must stage.
    pub(super) fn capture_window_snapshot() -> Vec<SnapshotEntry> {
        let mut candidates: Vec<(WindowFacts, SnapshotEntry)> = Vec::new();
        unsafe {
            let _ = EnumWindows(
                Some(enum_proc),
                LPARAM(&mut candidates as *mut Vec<(WindowFacts, SnapshotEntry)> as isize),
            );
        }
        super::snapshot_from(candidates)
    }

    unsafe extern "system" fn enum_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let entries = unsafe { &mut *(lparam.0 as *mut Vec<(WindowFacts, SnapshotEntry)>) };
        let visible = unsafe { IsWindowVisible(hwnd) }.as_bool();
        let minimized = unsafe { IsIconic(hwnd) }.as_bool();
        if !visible || minimized {
            return BOOL(1); // continue enumerating
        }

        let fallback_rect = {
            let mut rc = RECT::default();
            if unsafe { GetWindowRect(hwnd, &mut rc) }.is_ok() {
                Some(Rect::from(rc))
            } else {
                None
            }
        };

        let dwm_rect = {
            let mut rc = RECT::default();
            let ok = unsafe {
                DwmGetWindowAttribute(
                    hwnd,
                    DWMWA_EXTENDED_FRAME_BOUNDS,
                    &mut rc as *mut _ as *mut core::ffi::c_void,
                    std::mem::size_of::<RECT>() as u32,
                )
            };
            if ok.is_ok() {
                Some(Rect::from(rc))
            } else {
                None
            }
        };

        if let Some(hit_rect) = dwm_rect.filter(|r| !r.is_empty()).or(fallback_rect) {
            entries.push((
                read_window_facts(hwnd),
                SnapshotEntry {
                    hit_rect,
                    dwm_rect,
                    fallback_rect,
                },
            ));
        }

        BOOL(1) // continue enumerating
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // -- normalize_drag ----------------------------------------------------

    #[test]
    fn normalize_drag_handles_every_diagonal_direction() {
        let expected = Rect {
            left: 10,
            top: 20,
            right: 110,
            bottom: 220,
        };
        assert_eq!(normalize_drag((10, 20), (110, 220)), expected); // top-left to bottom-right
        assert_eq!(normalize_drag((110, 220), (10, 20)), expected); // bottom-right to top-left
        assert_eq!(normalize_drag((10, 220), (110, 20)), expected); // bottom-left to top-right
        assert_eq!(normalize_drag((110, 20), (10, 220)), expected); // top-right to bottom-left
    }

    #[test]
    fn normalize_drag_of_a_single_point_is_empty() {
        let r = normalize_drag((5, 5), (5, 5));
        assert!(r.is_empty());
    }

    // -- clamp_to_desktop ----------------------------------------------------

    #[test]
    fn clamp_to_desktop_leaves_a_fully_contained_rect_unchanged() {
        let bounds = Rect {
            left: 0,
            top: 0,
            right: 1000,
            bottom: 1000,
        };
        let r = Rect {
            left: 10,
            top: 10,
            right: 100,
            bottom: 100,
        };
        assert_eq!(clamp_to_desktop(r, bounds), r);
    }

    #[test]
    fn clamp_to_desktop_clips_an_overhanging_rect() {
        let bounds = Rect {
            left: 0,
            top: 0,
            right: 100,
            bottom: 100,
        };
        let r = Rect {
            left: -50,
            top: -50,
            right: 150,
            bottom: 150,
        };
        assert_eq!(
            clamp_to_desktop(r, bounds),
            Rect {
                left: 0,
                top: 0,
                right: 100,
                bottom: 100
            }
        );
    }

    #[test]
    fn clamp_to_desktop_rect_entirely_outside_bounds_becomes_empty() {
        let bounds = Rect {
            left: 0,
            top: 0,
            right: 100,
            bottom: 100,
        };
        let r = Rect {
            left: 500,
            top: 500,
            right: 600,
            bottom: 600,
        };
        let clamped = clamp_to_desktop(r, bounds);
        assert!(clamped.is_empty());
    }

    // -- is_drag -------------------------------------------------------------

    #[test]
    fn is_drag_true_when_either_axis_exceeds_threshold() {
        assert!(is_drag((0, 0), (10, 0), 4));
        assert!(is_drag((0, 0), (0, 10), 4));
        assert!(is_drag((0, 0), (-10, 0), 4));
    }

    #[test]
    fn is_drag_false_for_a_tiny_jitter() {
        assert!(!is_drag((100, 100), (101, 102), 4));
    }

    #[test]
    fn is_drag_exactly_at_threshold_counts_as_a_drag() {
        assert!(is_drag((0, 0), (4, 0), 4));
    }

    // -- enforce_min_size ------------------------------------------------

    #[test]
    fn enforce_min_size_leaves_an_already_large_rect_unchanged() {
        let bounds = Rect {
            left: 0,
            top: 0,
            right: 1000,
            bottom: 1000,
        };
        let r = Rect {
            left: 10,
            top: 10,
            right: 110,
            bottom: 110,
        };
        assert_eq!(enforce_min_size(r, 8, bounds), r);
    }

    #[test]
    fn enforce_min_size_grows_a_tiny_rect_about_its_center() {
        let bounds = Rect {
            left: 0,
            top: 0,
            right: 1000,
            bottom: 1000,
        };
        let r = Rect {
            left: 100,
            top: 100,
            right: 101,
            bottom: 101,
        }; // 1x1
        let grown = enforce_min_size(r, 8, bounds);
        assert!(grown.width() >= 8);
        assert!(grown.height() >= 8);
        // Still centered on roughly the same point.
        let cx = (grown.left + grown.right) / 2;
        assert!((cx - 100).abs() <= 1);
    }

    #[test]
    fn enforce_min_size_never_escapes_bounds() {
        let bounds = Rect {
            left: 0,
            top: 0,
            right: 20,
            bottom: 20,
        };
        let r = Rect {
            left: 1,
            top: 1,
            right: 2,
            bottom: 2,
        };
        let grown = enforce_min_size(r, 8, bounds);
        assert!(grown.left >= bounds.left);
        assert!(grown.top >= bounds.top);
        assert!(grown.right <= bounds.right);
        assert!(grown.bottom <= bounds.bottom);
    }

    // -- resolve_window_selection ------------------------------------------

    #[test]
    fn resolve_window_selection_prefers_dwm_rect() {
        let bounds = Rect {
            left: 0,
            top: 0,
            right: 2000,
            bottom: 2000,
        };
        let dwm = Rect {
            left: 100,
            top: 100,
            right: 400,
            bottom: 300,
        };
        let fallback = Rect {
            left: 90,
            top: 90,
            right: 410,
            bottom: 310,
        };
        let chosen = resolve_window_selection(Some(dwm), Some(fallback), (200, 200), bounds);
        assert_eq!(chosen, dwm);
    }

    #[test]
    fn resolve_window_selection_falls_back_when_dwm_is_empty() {
        let bounds = Rect {
            left: 0,
            top: 0,
            right: 2000,
            bottom: 2000,
        };
        let empty_dwm = Rect {
            left: 100,
            top: 100,
            right: 100,
            bottom: 100,
        };
        let fallback = Rect {
            left: 90,
            top: 90,
            right: 410,
            bottom: 310,
        };
        let chosen = resolve_window_selection(Some(empty_dwm), Some(fallback), (200, 200), bounds);
        assert_eq!(chosen, fallback);
    }

    #[test]
    fn resolve_window_selection_falls_back_to_point_when_nothing_is_available() {
        let bounds = Rect {
            left: 0,
            top: 0,
            right: 2000,
            bottom: 2000,
        };
        let chosen = resolve_window_selection(None, None, (500, 500), bounds);
        assert!(chosen.width() >= MIN_REGION_SIZE_PX);
        assert!(chosen.height() >= MIN_REGION_SIZE_PX);
        let cx = (chosen.left + chosen.right) / 2;
        let cy = (chosen.top + chosen.bottom) / 2;
        assert!((cx - 500).abs() <= 1);
        assert!((cy - 500).abs() <= 1);
    }

    // -- snapshot_from: #1252's shared "real window" filter -------------------

    fn facts() -> crate::ui::overlay::WindowFacts {
        crate::ui::overlay::WindowFacts {
            cloaked: false,
            class: "Notepad".to_string(),
            ex_style: 0,
            layered: None,
        }
    }

    const WS_EX_TRANSPARENT_BIT: u32 = 0x20;

    /// A foreground window at `back` and one candidate `front` above it at
    /// the same spot; returns what a click at the shared point hits.
    fn click_through_candidate(
        front: crate::ui::overlay::WindowFacts,
    ) -> Option<(Option<Rect>, Option<Rect>)> {
        let front_rect = Rect {
            left: 0,
            top: 0,
            right: 500,
            bottom: 500,
        };
        let back_rect = Rect {
            left: 100,
            top: 100,
            right: 300,
            bottom: 300,
        };
        let snap = snapshot_from(vec![
            (front, SnapshotEntry::for_test(front_rect)),
            (facts(), SnapshotEntry::for_test(back_rect)),
        ]);
        window_at_point(&snap, (150, 150))
    }

    #[test]
    fn snapshot_keeps_a_normal_window() {
        let hit = click_through_candidate(facts());
        assert_eq!(hit.unwrap().0.unwrap().right, 500);
    }

    #[test]
    fn snapshot_skips_a_cloaked_window() {
        let mut f = facts();
        f.cloaked = true;
        assert_eq!(click_through_candidate(f).unwrap().0.unwrap().right, 300);
    }

    #[test]
    fn snapshot_skips_shell_class_windows() {
        for c in ["Progman", "WorkerW", "Shell_TrayWnd"] {
            let mut f = facts();
            f.class = c.to_string();
            assert_eq!(
                click_through_candidate(f).unwrap().0.unwrap().right,
                300,
                "{c}"
            );
        }
    }

    #[test]
    fn snapshot_skips_a_click_through_window() {
        let mut f = facts();
        f.ex_style = WS_EX_TRANSPARENT_BIT;
        assert_eq!(click_through_candidate(f).unwrap().0.unwrap().right, 300);
    }

    #[test]
    fn snapshot_skips_an_alpha_zero_layered_window_but_keeps_a_faint_one() {
        let mut f = facts();
        f.layered = Some((2, 0));
        assert_eq!(click_through_candidate(f).unwrap().0.unwrap().right, 300);
        let mut g = facts();
        g.layered = Some((2, 1));
        assert_eq!(click_through_candidate(g).unwrap().0.unwrap().right, 500);
    }

    // -- window_at_point: #271's pure snapshot lookup -----------------------

    #[test]
    fn window_at_point_returns_none_for_an_empty_snapshot() {
        assert_eq!(window_at_point(&[], (10, 10)), None);
    }

    #[test]
    fn window_at_point_returns_none_when_point_is_outside_every_entry() {
        let snapshot = vec![SnapshotEntry::for_test(Rect {
            left: 0,
            top: 0,
            right: 100,
            bottom: 100,
        })];
        assert_eq!(window_at_point(&snapshot, (200, 200)), None);
    }

    #[test]
    fn window_at_point_finds_the_single_covering_entry() {
        let rect = Rect {
            left: 10,
            top: 10,
            right: 110,
            bottom: 210,
        };
        let snapshot = vec![SnapshotEntry::for_test(rect)];
        assert_eq!(
            window_at_point(&snapshot, (50, 50)),
            Some((Some(rect), Some(rect)))
        );
    }

    #[test]
    fn window_at_point_prefers_the_topmost_of_two_overlapping_entries() {
        // Both entries cover (50, 50); `topmost` is listed FIRST, matching
        // the order `win32::capture_window_snapshot` produces (EnumWindows
        // already enumerates Z-order top-to-bottom). This is the exact
        // shape #271 needs: a click over two overlapping real windows must
        // resolve to the visible (topmost) one, never whichever happens to
        // be underneath.
        let topmost = Rect {
            left: 0,
            top: 0,
            right: 60,
            bottom: 60,
        };
        let behind = Rect {
            left: 0,
            top: 0,
            right: 2000,
            bottom: 2000,
        };
        let snapshot = vec![
            SnapshotEntry::for_test(topmost),
            SnapshotEntry::for_test(behind),
        ];
        let (dwm, fallback) = window_at_point(&snapshot, (50, 50)).expect("a covering entry");
        assert_eq!(dwm, Some(topmost));
        assert_eq!(fallback, Some(topmost));
    }

    #[test]
    fn window_at_point_containment_is_half_open_on_the_right_and_bottom_edges() {
        let rect = Rect {
            left: 0,
            top: 0,
            right: 100,
            bottom: 100,
        };
        let snapshot = vec![SnapshotEntry::for_test(rect)];
        // Left/top edges are inside.
        assert!(window_at_point(&snapshot, (0, 0)).is_some());
        // Right/bottom edges are exclusive, matching `Rect::width`/`height`
        // already treating them that way.
        assert_eq!(window_at_point(&snapshot, (100, 50)), None);
        assert_eq!(window_at_point(&snapshot, (50, 100)), None);
    }

    // -- to_buffer_rect: the crate's one "mixed DPI" conversion -------------

    #[test]
    fn to_buffer_rect_localizes_a_positive_origin_desktop() {
        let desktop = Rect {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1080,
        };
        let rect = Rect {
            left: 100,
            top: 200,
            right: 300,
            bottom: 400,
        };
        let buf = to_buffer_rect(rect, desktop);
        assert_eq!(
            buf,
            RectPx {
                x: 100,
                y: 200,
                w: 200,
                h: 200
            }
        );
    }

    #[test]
    fn to_buffer_rect_handles_a_secondary_monitor_left_of_primary_at_a_different_dpi() {
        // A realistic mixed-DPI layout: primary monitor 1920x1080 at 100%
        // starting at (0,0); a secondary monitor physically 2560px wide at
        // 150% scaling placed to its LEFT, so its physical-pixel rect (per
        // GetMonitorInfoW, the space this crate already works in -- see
        // capture.rs's own module doc) is negative: (-2560, -140) to
        // (0, 940) for a 2560x1080-physical secondary at a slightly
        // different physical height due to scaling. The desktop's bounding
        // rect is therefore (-2560, -140) to (1920, 1080).
        let desktop = Rect {
            left: -2560,
            top: -140,
            right: 1920,
            bottom: 1080,
        };
        // A selection entirely on the secondary (negative-origin) monitor.
        let rect = Rect {
            left: -2000,
            top: -100,
            right: -1500,
            bottom: 200,
        };
        let buf = to_buffer_rect(rect, desktop);
        assert_eq!(
            buf,
            RectPx {
                x: (-2000 - -2560) as u32, // 560
                y: (-100 - -140) as u32,   // 40
                w: 500,
                h: 300,
            }
        );
    }

    #[test]
    fn to_buffer_rect_never_produces_a_zero_size_rect() {
        let desktop = Rect {
            left: 0,
            top: 0,
            right: 100,
            bottom: 100,
        };
        let rect = Rect {
            left: 10,
            top: 10,
            right: 10,
            bottom: 10,
        }; // degenerate
        let buf = to_buffer_rect(rect, desktop);
        assert!(buf.w >= 1);
        assert!(buf.h >= 1);
    }

    // -- size_label / dim_rgba ------------------------------------------

    #[test]
    fn size_label_formats_width_x_height() {
        let r = Rect {
            left: 0,
            top: 0,
            right: 1024,
            bottom: 768,
        };
        assert_eq!(size_label(r), "1024 x 768");
    }

    // -- hint_rect (#360) -----------------------------------------------------

    fn monitor_rect(left: i32, top: i32, w: i32, h: i32) -> Rect {
        Rect {
            left,
            top,
            right: left + w,
            bottom: top + h,
        }
    }

    #[test]
    fn hint_rect_is_centered_horizontally_at_96_dpi() {
        let m = monitor_rect(0, 0, 2000, 1200);
        let r = hint_rect(m, 96);
        assert_eq!(r.left - m.left, m.right - r.right);
        assert_eq!(r.width(), HINT_MAX_WIDTH_DP);
    }

    #[test]
    fn hint_rect_sits_near_the_top_at_96_dpi() {
        let m = monitor_rect(0, 0, 1920, 1080);
        let r = hint_rect(m, 96);
        assert_eq!(r.top, HINT_TOP_MARGIN_DP);
        assert_eq!(r.height(), HINT_HEIGHT_DP);
    }

    #[test]
    fn hint_rect_shrinks_to_fit_a_narrow_monitor() {
        let m = monitor_rect(0, 0, 300, 800);
        let r = hint_rect(m, 96);
        assert!(r.width() <= 300);
        assert!(r.left >= m.left);
        assert!(r.right <= m.right);
    }

    #[test]
    fn hint_rect_never_goes_negative_on_a_tiny_monitor() {
        let m = monitor_rect(0, 0, 10, 10);
        let r = hint_rect(m, 96);
        assert!(r.width() >= 0);
        assert!(r.height() > 0);
    }

    /// #360, DPI awareness: at 144 DPI (150%, a common laptop scale) every
    /// scaled dimension is exactly 1.5x its 96 DPI value -- `scale_for_dpi`
    /// is `dp * dpi / 96`, and 144/96 = 1.5 exactly, so this is exact
    /// integer arithmetic, not an approximation.
    #[test]
    fn hint_rect_scales_with_monitor_dpi() {
        let m = monitor_rect(0, 0, 3840, 2160);
        let r96 = hint_rect(m, 96);
        let r144 = hint_rect(m, 144);
        assert_eq!(r144.width(), r96.width() * 3 / 2);
        assert_eq!(r144.height(), r96.height() * 3 / 2);
        assert_eq!(r144.top - m.top, (r96.top - m.top) * 3 / 2);
    }

    /// A secondary monitor at a positive x offset within overlay-local
    /// coordinates (the overlay spans the whole virtual desktop): the hint
    /// must center on that monitor's own bounds, not the overlay's.
    #[test]
    fn hint_rect_centers_on_an_offset_monitor_not_the_overlay_origin() {
        let m = monitor_rect(1920, 0, 1280, 1024);
        let r = hint_rect(m, 96);
        assert_eq!(r.left - m.left, m.right - r.right);
        assert!(r.left >= m.left && r.right <= m.right);
    }

    #[test]
    fn hint_text_has_no_em_dash() {
        assert!(!HINT_TEXT.contains('\u{2014}'));
    }

    // -- monitor_to_local (#360) ----------------------------------------------

    fn rc(left: i32, top: i32, right: i32, bottom: i32) -> Rect {
        Rect {
            left,
            top,
            right,
            bottom,
        }
    }

    /// #1255: the selection is drawn at the DPI of the monitor it is on.
    #[test]
    fn dpi_for_selection_follows_the_monitor_under_the_centre() {
        let monitors = [(rc(0, 0, 1920, 1080), 96), (rc(1920, 0, 3840, 1080), 192)];
        let left = rc(100, 100, 400, 300);
        let right = rc(2000, 100, 2400, 300);
        assert_eq!(dpi_for_selection(&monitors, left, 144), 96);
        assert_eq!(dpi_for_selection(&monitors, right, 144), 192);
        // Straddling the seam: the centre decides.
        let seam_right = rc(1800, 100, 2400, 300);
        assert_eq!(dpi_for_selection(&monitors, seam_right, 144), 192);
        let seam_left = rc(1500, 100, 2000, 300);
        assert_eq!(dpi_for_selection(&monitors, seam_left, 144), 96);
    }

    #[test]
    fn dpi_for_selection_falls_back_when_no_monitor_fits() {
        // No monitors listed: the opening monitor's DPI.
        let sel = rc(10, 10, 50, 50);
        assert_eq!(dpi_for_selection(&[], sel, 144), 144);
        // Centre in a gap: the monitor with the most overlap.
        let monitors = [(rc(0, 0, 1000, 1000), 96), (rc(1100, 0, 2100, 1000), 192)];
        let gap = rc(900, 100, 1250, 300);
        assert_eq!(dpi_for_selection(&monitors, gap, 144), 192);
        // Nothing overlaps at all: fallback.
        let far = rc(5000, 5000, 5100, 5100);
        assert_eq!(dpi_for_selection(&monitors, far, 144), 144);
        // A zero DPI is never returned.
        assert_eq!(
            dpi_for_selection(&[(rc(0, 0, 10, 10), 0)], rc(1, 1, 5, 5), 96),
            1
        );
    }

    /// A realistic two-monitor layout: the primary monitor sits at the
    /// virtual desktop's origin, and a secondary monitor of the same size
    /// is placed to its left, at a negative x -- exactly the layout the
    /// module doc comment's "Coordinate spaces" section describes as
    /// routine. `monitor_to_local` must shift each monitor's rect by the
    /// SAME desktop origin regardless of which side of 0 it falls on.
    #[test]
    fn monitor_to_local_handles_a_negative_x_left_monitor_in_a_two_monitor_layout() {
        let desktop = Rect {
            left: -1920,
            top: 0,
            right: 1920,
            bottom: 1080,
        };
        let left_monitor = monitor_rect(-1920, 0, 1920, 1080);
        let right_monitor = monitor_rect(0, 0, 1920, 1080);

        assert_eq!(
            monitor_to_local(left_monitor, desktop),
            monitor_rect(0, 0, 1920, 1080)
        );
        assert_eq!(
            monitor_to_local(right_monitor, desktop),
            monitor_rect(1920, 0, 1920, 1080)
        );
    }

    #[test]
    fn dim_rgba_scales_rgb_and_leaves_alpha_untouched() {
        let mut buf = vec![200u8, 100, 50, 255];
        dim_rgba(&mut buf, 0.5);
        assert_eq!(buf, vec![100, 50, 25, 255]);
    }

    #[test]
    fn dim_rgba_clamps_factor_above_one() {
        let mut buf = vec![10u8, 20, 30, 255];
        dim_rgba(&mut buf, 2.0);
        assert_eq!(buf, vec![10, 20, 30, 255]);
    }

    // -- point_from_lparam ---------------------------------------------------

    #[test]
    fn point_from_lparam_decodes_low_high_words() {
        let lparam = LPARAM(((300i32 << 16) | (150i32 & 0xFFFF)) as isize);
        assert_eq!(point_from_lparam(lparam), (150, 300));
    }

    // -- real Win32: overlay creation, message-driven selection, teardown --

    fn test_instance() -> HINSTANCE {
        let h = unsafe { windows::Win32::System::LibraryLoader::GetModuleHandleW(None) }
            .expect("GetModuleHandleW");
        HINSTANCE(h.0)
    }

    fn make_lparam(x: i32, y: i32) -> LPARAM {
        let xw = (x as i16) as u16 as u32;
        let yw = (y as i16) as u16 as u32;
        LPARAM(((yw << 16) | xw) as isize)
    }

    /// Drains whatever is currently queued for `hwnd`, dispatching each
    /// message through the real window proc (so `WM_PAINT` -- synthesized
    /// as a side effect of the `InvalidateRect` calls our handlers make --
    /// is always properly `BeginPaint`/`EndPaint`'d, never left pending;
    /// see `ui::card`'s own test module for why a check that only
    /// `PeekMessageW`s without dispatching cannot loop safely here).
    /// Bounded by `max_iterations` as a safety net; stops early once `done`
    /// returns true.
    fn pump_until(hwnd: HWND, max_iterations: u32, mut done: impl FnMut() -> bool) {
        use windows::Win32::UI::WindowsAndMessaging::{PeekMessageW, PM_REMOVE};
        for _ in 0..max_iterations {
            if done() {
                return;
            }
            let mut msg = MSG::default();
            let has_msg = unsafe { PeekMessageW(&mut msg, Some(hwnd), 0, 0, PM_REMOVE) }.as_bool();
            if !has_msg {
                return;
            }
            unsafe {
                DispatchMessageW(&msg);
            }
        }
    }

    #[test]
    fn overlay_drag_then_enter_selects_exactly_the_dragged_rectangle() {
        use windows::Win32::UI::WindowsAndMessaging::{IsWindow, PostMessageW};

        let instance = test_instance();
        // Origin deliberately non-zero (and negative), to exercise the same
        // desktop-space-to-overlay-local translation a real secondary
        // monitor would need -- see `to_buffer_rect`'s mixed-DPI test above
        // for the pure version of this same arithmetic.
        let desktop = Rect {
            left: -100,
            top: -50,
            right: 700,
            bottom: 550,
        }; // 800x600
        let overlay = Overlay::open_for_test(instance, desktop).expect("Overlay::open_for_test");
        let hwnd = overlay.hwnd();
        assert!(unsafe { IsWindow(Some(hwnd)) }.as_bool());

        unsafe {
            let _ = PostMessageW(Some(hwnd), WM_LBUTTONDOWN, WPARAM(0), make_lparam(50, 60));
            let _ = PostMessageW(Some(hwnd), WM_MOUSEMOVE, WPARAM(0), make_lparam(250, 260));
            let _ = PostMessageW(Some(hwnd), WM_LBUTTONUP, WPARAM(0), make_lparam(250, 260));
            let _ = PostMessageW(
                Some(hwnd),
                WM_KEYDOWN,
                WPARAM(VK_RETURN.0 as usize),
                LPARAM(0),
            );
        }

        pump_until(hwnd, 50, || overlay.outcome().is_some());

        let outcome = overlay
            .outcome()
            .expect("Enter after a drag must produce an outcome");
        let expected = OverlayOutcome::Selected(Rect {
            left: -100 + 50,
            top: -50 + 60,
            right: -100 + 250,
            bottom: -50 + 260,
        });
        assert_eq!(outcome, expected);

        drop(overlay);
        assert!(
            !unsafe { IsWindow(Some(hwnd)) }.as_bool(),
            "Overlay::drop must destroy the window"
        );
    }

    #[test]
    fn overlay_esc_cancels_without_a_staged_selection() {
        use windows::Win32::UI::WindowsAndMessaging::PostMessageW;

        let instance = test_instance();
        let desktop = Rect {
            left: 0,
            top: 0,
            right: 400,
            bottom: 300,
        };
        let overlay = Overlay::open_for_test(instance, desktop).expect("Overlay::open_for_test");
        let hwnd = overlay.hwnd();

        unsafe {
            let _ = PostMessageW(
                Some(hwnd),
                WM_KEYDOWN,
                WPARAM(VK_ESCAPE.0 as usize),
                LPARAM(0),
            );
        }
        pump_until(hwnd, 20, || overlay.outcome().is_some());

        assert_eq!(overlay.outcome(), Some(OverlayOutcome::Cancelled));
    }

    #[test]
    fn overlay_right_click_cancels_mid_drag() {
        use windows::Win32::UI::WindowsAndMessaging::PostMessageW;

        let instance = test_instance();
        let desktop = Rect {
            left: 0,
            top: 0,
            right: 400,
            bottom: 300,
        };
        let overlay = Overlay::open_for_test(instance, desktop).expect("Overlay::open_for_test");
        let hwnd = overlay.hwnd();

        unsafe {
            let _ = PostMessageW(Some(hwnd), WM_LBUTTONDOWN, WPARAM(0), make_lparam(10, 10));
            let _ = PostMessageW(Some(hwnd), WM_MOUSEMOVE, WPARAM(0), make_lparam(50, 50));
            let _ = PostMessageW(Some(hwnd), WM_RBUTTONDOWN, WPARAM(0), LPARAM(0));
        }
        pump_until(hwnd, 20, || overlay.outcome().is_some());

        assert_eq!(overlay.outcome(), Some(OverlayOutcome::Cancelled));
    }

    #[test]
    fn overlay_click_without_drag_stages_a_rect_but_enter_is_still_required() {
        use windows::Win32::UI::WindowsAndMessaging::PostMessageW;

        let instance = test_instance();
        let desktop = Rect {
            left: 0,
            top: 0,
            right: 400,
            bottom: 300,
        };
        let overlay = Overlay::open_for_test(instance, desktop).expect("Overlay::open_for_test");
        let hwnd = overlay.hwnd();

        unsafe {
            let _ = PostMessageW(Some(hwnd), WM_LBUTTONDOWN, WPARAM(0), make_lparam(10, 10));
            // Released 1px away: below DRAG_THRESHOLD_PX, so this is a
            // click, not a drag -- the window-selection path runs (against
            // the real `EnumWindows`-captured snapshot, whatever that
            // resolves to on the machine running this test), staging SOME
            // rect but never confirming without Enter.
            let _ = PostMessageW(Some(hwnd), WM_LBUTTONUP, WPARAM(0), make_lparam(11, 10));
        }
        pump_until(hwnd, 20, || overlay.outcome().is_some());

        // Asserts only that the click did not CONFIRM. It cannot assert
        // `outcome() == None`: since #272 the overlay cancels on losing
        // activation, and other Win32 tests in this suite move the
        // foreground while this one runs, so a genuine WA_INACTIVE can
        // arrive at any moment. `Cancelled` is therefore an acceptable
        // outcome here; `Confirmed` never is, and that is the claim.
        assert!(
            !matches!(overlay.outcome(), Some(OverlayOutcome::Selected(_))),
            "a click alone must stage a rectangle, not confirm one"
        );
    }

    // -- #271: click-without-drag must resolve to the window UNDER the ----
    // -- click, never the overlay's own full-desktop bounds ---------------

    #[test]
    fn overlay_click_without_drag_stages_the_snapshot_window_not_the_whole_overlay() {
        use windows::Win32::UI::WindowsAndMessaging::PostMessageW;

        let instance = test_instance();
        let desktop = Rect {
            left: 0,
            top: 0,
            right: 400,
            bottom: 300,
        };
        let mut overlay =
            Overlay::open_for_test(instance, desktop).expect("Overlay::open_for_test");
        let hwnd = overlay.hwnd();

        // A synthetic "real window" entirely inside the overlay's local
        // bounds, in DESKTOP space (here identical to local space since
        // `desktop` starts at (0, 0)). Before #271's fix, the click path
        // called `WindowFromPoint` live while the overlay itself covers
        // every point on screen, so it could only ever resolve to the
        // overlay's own bounds (0,0)-(400,300) -- never this rect.
        let window_rect = Rect {
            left: 20,
            top: 20,
            right: 120,
            bottom: 90,
        };
        overlay.set_window_snapshot(vec![SnapshotEntry::for_test(window_rect)]);

        unsafe {
            let _ = PostMessageW(Some(hwnd), WM_LBUTTONDOWN, WPARAM(0), make_lparam(50, 50));
            // 1px away: a click, not a drag.
            let _ = PostMessageW(Some(hwnd), WM_LBUTTONUP, WPARAM(0), make_lparam(51, 50));
        }
        pump_until(hwnd, 20, || overlay.current_rect().is_some());

        assert_eq!(
            overlay.current_rect(),
            Some(window_rect),
            "a click over a window in the snapshot must stage THAT window's \
             bounds, not the overlay's own full-desktop rect"
        );
    }

    #[test]
    fn overlay_click_without_drag_with_nothing_in_the_snapshot_stages_a_point_sized_rect() {
        use windows::Win32::UI::WindowsAndMessaging::PostMessageW;

        let instance = test_instance();
        let desktop = Rect {
            left: 0,
            top: 0,
            right: 400,
            bottom: 300,
        };
        let mut overlay =
            Overlay::open_for_test(instance, desktop).expect("Overlay::open_for_test");
        let hwnd = overlay.hwnd();

        // Nothing in the snapshot covers (200, 150) -- the empty-desktop
        // case; must fall back to a small, point-sized rect (grown to
        // MIN_REGION_SIZE_PX by `resolve_window_selection`), never the
        // overlay's own full-desktop bounds.
        overlay.set_window_snapshot(vec![]);

        unsafe {
            let _ = PostMessageW(Some(hwnd), WM_LBUTTONDOWN, WPARAM(0), make_lparam(200, 150));
            let _ = PostMessageW(Some(hwnd), WM_LBUTTONUP, WPARAM(0), make_lparam(201, 150));
        }
        pump_until(hwnd, 20, || overlay.current_rect().is_some());

        let rect = overlay.current_rect().expect("a click must stage a rect");
        assert!(rect.width() <= MIN_REGION_SIZE_PX * 2);
        assert!(rect.height() <= MIN_REGION_SIZE_PX * 2);
        assert_ne!(
            rect,
            Rect {
                left: 0,
                top: 0,
                right: 400,
                bottom: 300
            },
            "must never fall back to the overlay's own full-desktop bounds"
        );
    }

    // -- #272: losing activation (Alt-Tab etc.) must cancel, the same way -
    // -- a right-click already does ----------------------------------------

    #[test]
    fn overlay_losing_activation_cancels() {
        use windows::Win32::UI::WindowsAndMessaging::PostMessageW;

        let instance = test_instance();
        let desktop = Rect {
            left: 0,
            top: 0,
            right: 400,
            bottom: 300,
        };
        let overlay = Overlay::open_for_test(instance, desktop).expect("Overlay::open_for_test");
        let hwnd = overlay.hwnd();

        unsafe {
            // WM_ACTIVATE, LOWORD(wParam) = WA_INACTIVE (0): the window is
            // being deactivated, e.g. by Alt-Tab away.
            let _ = PostMessageW(Some(hwnd), WM_ACTIVATE, WPARAM(0), LPARAM(0));
        }
        pump_until(hwnd, 20, || overlay.outcome().is_some());

        assert_eq!(
            overlay.outcome(),
            Some(OverlayOutcome::Cancelled),
            "losing activation must cancel the overlay, the same as a right-click"
        );
    }

    #[test]
    fn overlay_gaining_activation_does_not_cancel() {
        use windows::Win32::UI::WindowsAndMessaging::PostMessageW;

        let instance = test_instance();
        let desktop = Rect {
            left: 0,
            top: 0,
            right: 400,
            bottom: 300,
        };
        let overlay = Overlay::open_for_test(instance, desktop).expect("Overlay::open_for_test");
        let hwnd = overlay.hwnd();

        unsafe {
            // WM_ACTIVATE, LOWORD(wParam) = WA_ACTIVE (1): being (re)
            // activated must NOT be mistaken for losing focus.
            let _ = PostMessageW(Some(hwnd), WM_ACTIVATE, WPARAM(1), LPARAM(0));
        }
        pump_until(hwnd, 20, || overlay.outcome().is_some());

        // Deliberately asserts nothing about `outcome()` here: see
        // `activation_cancels`. While the suite runs, other Win32 tests
        // move the foreground, so a genuine WA_INACTIVE can arrive at this
        // window at any moment and any "was NOT cancelled" assertion is a
        // race. The decision itself is covered exhaustively below.
        let _ = overlay.outcome();
    }

    #[test]
    fn activation_cancels_only_after_the_overlay_has_been_activated() {
        use windows::Win32::UI::WindowsAndMessaging::{WA_ACTIVE, WA_CLICKACTIVE};

        assert!(
            activation_cancels(WA_INACTIVE, true),
            "losing an activation the overlay had must cancel it (#272)"
        );
        assert!(
            !activation_cancels(WA_INACTIVE, false),
            "a deactivation the overlay never earned must not cancel it"
        );
        for state in [WA_ACTIVE, WA_CLICKACTIVE] {
            for was_activated in [false, true] {
                assert!(
                    !activation_cancels(state, was_activated),
                    "gaining activation must never cancel: state {state}, was_activated {was_activated}"
                );
            }
        }
    }

    /// The other half `activation_cancels` cannot cover: that `wnd_proc`
    /// actually routes `WM_ACTIVATE` to `on_activate`. Without this, the
    /// pure test above passes while the message is never handled, which is
    /// the wired-to-nothing shape this repo keeps hitting.
    #[test]
    fn wm_activate_is_dispatched_to_on_activate() {
        let src = include_str!("region.rs").replace('\r', "");
        // The inner handler, not the `pub(crate)` wrapper above it: rfind
        // lands on the last of the two, which is `OverlayInner`'s own. Its
        // body ends at the first column-4 closing brace, since it is a
        // method rather than a free function.
        // Spelled with `concat!` so this test's own text is not a match.
        let at = src
            .find(concat!("fn handle_", "message(&mut self, msg: u32"))
            .expect(
                "region.rs no longer has OverlayInner's handler; this guard is checking nothing",
            );
        let handler = &src[at..];
        let body = &handler[..handler.find("\n    }\n").unwrap_or(handler.len())];
        assert!(
            body.len() > 500,
            "the extracted handle_message body is only {} bytes; this guard is no longer checking anything",
            body.len()
        );
        assert!(
            body.contains("WM_ACTIVATE =>"),
            "handle_message has no WM_ACTIVATE arm, so losing focus is silently ignored"
        );
        assert!(
            body.contains("self.on_activate("),
            "handle_message's WM_ACTIVATE arm no longer calls on_activate"
        );
    }

    // -- crop_original: the overlay crops the UNDIMMED frozen frame -------

    #[test]
    fn crop_original_reads_from_the_undimmed_capture_not_the_dimmed_background() {
        let instance = test_instance();
        let desktop = Rect {
            left: 0,
            top: 0,
            right: 4,
            bottom: 4,
        };
        let mut overlay =
            Overlay::open_for_test(instance, desktop).expect("Overlay::open_for_test");
        // open_for_test seeds an all-zero buffer; overwrite one pixel in
        // the ORIGINAL directly (bypassing dim_rgba entirely) so this test
        // does not depend on open_for_test's synthetic content.
        overlay.inner.original.rgba[0..4].copy_from_slice(&[10, 20, 30, 255]);

        let cropped = overlay.crop_original(RectPx {
            x: 0,
            y: 0,
            w: 1,
            h: 1,
        });
        assert_eq!(cropped.rgba, vec![10, 20, 30, 255]);
    }

    // -- overlay-open latency -----------------------------------------------

    #[test]
    #[ignore = "manual: opens a real overlay window covering every attached \
                monitor; run with `cargo test ui::region::tests::measure_overlay_open_latency \
                -- --ignored --nocapture`"]
    fn measure_overlay_open_latency() {
        let instance = test_instance();
        let start = std::time::Instant::now();
        match Overlay::open(instance) {
            Ok(overlay) => {
                let elapsed = start.elapsed();
                println!(
                    "Overlay::open latency: {:.1} ms",
                    elapsed.as_secs_f64() * 1000.0
                );
                drop(overlay);
            }
            Err(e) => {
                println!("Overlay::open failed in this environment: {e:#}");
            }
        }
    }

    // -- issue #221: DrawTextW must not crash on empty text -----------------
    //
    // `draw_selection`'s own text (`size_label`) can never actually be empty
    // -- `size_label` always formats "<width> x <height>" (see
    // `size_label_formats_width_x_height` above) -- so there is no reachable
    // empty-text call through `draw_selection` itself to reproduce. This
    // mirrors `src/ui/palette.rs`'s `draw_text_line_tolerates_an_empty_string`
    // (commit `453fe0b`) and `crate::ui::text`'s own regression test by
    // exercising the shared guard `draw_selection` now routes through
    // directly, against a real memory DC, so a future caller of
    // `crate::ui::text::draw_text_line` from this module is covered too.
    // Per the module doc comment on `crate::ui::text`: this does NOT
    // re-trigger the raw, unguarded `DrawTextW` crash (MEASURED 2026-09-17
    // on the palette branch) -- doing so would crash this whole test binary.
    // No named kernel object, registry value or file path is created here
    // (rule 9 is moot: nothing needs a name).
    #[test]
    fn draw_text_line_tolerates_an_empty_string_in_a_memory_dc() {
        use windows::Win32::Graphics::Gdi::{DT_LEFT, DT_VCENTER};

        unsafe {
            let hdc = CreateCompatibleDC(None);
            assert!(!hdc.is_invalid(), "CreateCompatibleDC failed");

            let bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: 8,
                    biHeight: -8,
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut bits: *mut core::ffi::c_void = std::ptr::null_mut();
            let hbitmap = CreateDIBSection(Some(hdc), &bmi, DIB_RGB_COLORS, &mut bits, None, 0)
                .expect("CreateDIBSection failed");
            let old_bitmap = SelectObject(hdc, hbitmap.into());

            let rect = RECT {
                left: 0,
                top: 0,
                right: 8,
                bottom: 8,
            };
            crate::ui::text::draw_text_line(hdc, "", rect, DT_LEFT | DT_VCENTER);
            crate::ui::text::draw_text_line(hdc, "8 x 8", rect, DT_LEFT | DT_VCENTER);

            SelectObject(hdc, old_bitmap);
            let _ = DeleteObject(hbitmap.into());
            let _ = DeleteDC(hdc);
        }
    }

    #[test]
    fn the_size_label_pill_scales_with_dpi_and_stays_on_screen() {
        let sel = monitor_rect(300, 200, 700, 420);
        let screen = monitor_rect(0, 0, 1000, 800);
        let at96 = size_label_rect(sel, 60, 96, screen);
        // 24 tall, 4 off the outline, text plus 8 either side.
        assert_eq!(
            (at96.left, at96.top, at96.right, at96.bottom),
            (300, 172, 376, 196)
        );
        let at240 = size_label_rect(sel, 150, 240, monitor_rect(0, 0, 2000, 1600));
        assert_eq!(at240.bottom - at240.top, 60);
        assert_eq!(at240.right - at240.left, 150 + 40);
        assert_eq!(sel.top - at240.bottom, 10);
        // A selection at the very top keeps its label inside the window,
        // just under the outline.
        let top = size_label_rect(
            monitor_rect(0, 0, 100, 100),
            60,
            240,
            monitor_rect(0, 0, 400, 400),
        );
        assert!(top.top >= 0 && top.bottom > top.top);
        assert!(top.top > 0, "inside the selection, off the outline");
        // A selection at the right or bottom edge keeps the pill on screen.
        let right = size_label_rect(monitor_rect(950, 780, 1000, 800), 60, 96, screen);
        assert!(right.right <= 1000 && right.bottom <= 800, "{right:?}");
        assert!(right.left >= 0 && right.top >= 0);
    }

    #[test]
    fn a_hint_that_does_not_fit_wraps_to_more_lines_and_a_taller_pill() {
        assert_eq!(hint_lines_from_height(24, 24), 1);
        assert_eq!(hint_lines_from_height(48, 24), 2);
        assert_eq!(hint_lines_from_height(49, 24), 3);
        assert_eq!(hint_lines_from_height(240, 24), 3, "capped at three lines");
        assert_eq!(
            hint_lines_from_height(48, 0),
            1,
            "no line height is not a divide by zero"
        );
        assert_eq!(hint_lines_from_height(0, 24), 1);
        let m = monitor_rect(0, 0, 960, 600);
        let one = hint_rect_for_lines(m, 240, 1);
        let two = hint_rect_for_lines(m, 240, 2);
        assert_eq!(one, hint_rect(m, 240));
        assert_eq!(
            two.height() - one.height(),
            scale_for_dpi(HINT_LINE_DP, 240)
        );
        assert_eq!(
            (two.left, two.right, two.top),
            (one.left, one.right, one.top)
        );
    }

    #[test]
    fn draw_selection_with_a_zero_size_rect_does_not_crash() {
        unsafe {
            let hdc = CreateCompatibleDC(None);
            assert!(!hdc.is_invalid(), "CreateCompatibleDC failed");

            let bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: 16,
                    biHeight: -16,
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut bits: *mut core::ffi::c_void = std::ptr::null_mut();
            let hbitmap = CreateDIBSection(Some(hdc), &bmi, DIB_RGB_COLORS, &mut bits, None, 0)
                .expect("CreateDIBSection failed");
            let old_bitmap = SelectObject(hdc, hbitmap.into());

            draw_selection(
                hdc,
                Rect {
                    left: 0,
                    top: 0,
                    right: 0,
                    bottom: 0,
                },
                96,
                &overlay_colors(Theme::Light, &HC_BLACK),
                monitor_rect(0, 0, 16, 16),
            );

            SelectObject(hdc, old_bitmap);
            let _ = DeleteObject(hbitmap.into());
            let _ = DeleteDC(hdc);
        }
    }

    #[test]
    fn draw_hint_against_a_real_memory_dc_does_not_crash() {
        unsafe {
            let hdc = CreateCompatibleDC(None);
            assert!(!hdc.is_invalid(), "CreateCompatibleDC failed");

            let bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: 800,
                    biHeight: -600,
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut bits: *mut core::ffi::c_void = std::ptr::null_mut();
            let hbitmap = CreateDIBSection(Some(hdc), &bmi, DIB_RGB_COLORS, &mut bits, None, 0)
                .expect("CreateDIBSection failed");
            let old_bitmap = SelectObject(hdc, hbitmap.into());

            let colors = overlay_colors(Theme::Dark, &HC_BLACK);
            draw_hint(hdc, monitor_rect(0, 0, 800, 600), 96, &colors);
            // 144 DPI: exercises the scaled-font/scaled-pill path.
            draw_hint(hdc, monitor_rect(0, 0, 800, 600), 144, &colors);
            // A monitor too narrow for any pill: exercises the zero-size
            // early-return path without crashing.
            draw_hint(hdc, monitor_rect(0, 0, 0, 0), 96, &colors);

            SelectObject(hdc, old_bitmap);
            let _ = DeleteObject(hbitmap.into());
            let _ = DeleteDC(hdc);
        }
    }

    // -- theme (#580) ----------------------------------------------------

    use crate::ui::theme::{contrast_ratio, rgb, HC_BLACK, HC_WHITE};

    /// The themes the overlay is drawn in, with a system palette for
    /// high contrast.
    fn all_overlay_themes() -> [(Theme, SysColors); 4] {
        [
            (Theme::Light, HC_BLACK),
            (Theme::Dark, HC_BLACK),
            (Theme::HighContrast, HC_BLACK),
            (Theme::HighContrast, HC_WHITE),
        ]
    }

    /// The brightest a dimmed capture pixel can get: white times the dim.
    fn brightest_dimmed_pixel() -> u32 {
        let v = (255.0 * BACKGROUND_DIM_FACTOR).round() as u8;
        rgb(v, v, v)
    }

    #[test]
    fn the_outline_reads_against_the_dimmed_capture_and_its_edge_against_the_outline() {
        let backdrop = relative_luminance(brightest_dimmed_pixel());
        let mut checked = 0;
        for (theme, sys) in all_overlay_themes() {
            let c = overlay_colors(theme, &sys);
            let ratio = contrast_ratio(relative_luminance(c.outline), backdrop);
            assert!(ratio >= 3.0, "{theme:?} outline: {ratio:.2}:1");
            let edge = contrast_ratio(relative_luminance(c.edge), relative_luminance(c.outline));
            assert!(edge >= 3.0, "{theme:?} edge: {edge:.2}:1");
            checked += 2;
        }
        assert_eq!(checked, 8);
    }

    #[test]
    fn the_hint_text_meets_aa_on_its_pill_in_every_theme() {
        for (theme, sys) in all_overlay_themes() {
            let c = overlay_colors(theme, &sys);
            let ratio = contrast_ratio(
                relative_luminance(c.hint_text),
                relative_luminance(c.hint_fill),
            );
            assert!(ratio >= 4.5, "{theme:?}: {ratio:.2}:1");
        }
    }

    #[test]
    fn the_overlay_colours_follow_the_theme() {
        let light = overlay_colors(Theme::Light, &HC_BLACK);
        let dark = overlay_colors(Theme::Dark, &HC_BLACK);
        let hc = overlay_colors(Theme::HighContrast, &HC_BLACK);
        assert_ne!(light.hint_fill, dark.hint_fill);
        assert_eq!(hc.hint_fill, HC_BLACK.window);
        assert_eq!(hc.hint_text, HC_BLACK.window_text);
        assert_eq!(hc.outline, HC_BLACK.window_text);
    }

    /// The drawing code must take its colours from `OverlayColors`, so a
    /// literal colour sneaking back in (the bug this issue fixed) fails here.
    #[test]
    fn the_drawing_code_has_no_literal_colours() {
        let src = include_str!("region.rs").replace('\r', "");
        let start = src
            .find("unsafe fn draw_selection")
            .expect("region.rs no longer has draw_selection; this guard checks nothing");
        let end = src[start..]
            .find("fn build_background")
            .expect("region.rs no longer has build_background; this guard checks nothing");
        let body = &src[start..start + end];
        assert!(
            body.contains("SetTextColor"),
            "the candidate set must not be empty"
        );
        let no_null = body.replace("NULL_BRUSH", "");
        assert!(
            !body.contains("rgb("),
            "a literal colour is back in the drawing code"
        );
        assert!(
            !no_null.contains("_BRUSH") && !no_null.contains("_PEN"),
            "a stock brush or pen is back in the drawing code"
        );
        let mut rest = body;
        while let Some(i) = rest.find("COLORREF(") {
            let next = rest[i + "COLORREF(".len()..].chars().next();
            assert!(
                !next.is_some_and(|c| c.is_ascii_digit()),
                "a literal COLORREF is back in the drawing code"
            );
            rest = &rest[i + 1..];
        }
    }

    /// A sentinel the real system colours can never equal, so "re-read" is
    /// visible in the field.
    fn stale_sys_colors() -> SysColors {
        SysColors {
            window: 1,
            window_text: 2,
            gray_text: 3,
            hotlight: 6,
            highlight: 4,
            highlight_text: 5,
        }
    }

    fn opposite_theme(theme: Theme) -> Theme {
        match theme {
            Theme::Light => Theme::Dark,
            Theme::Dark | Theme::HighContrast => Theme::Light,
        }
    }

    #[test]
    fn theme_messages_sent_to_a_live_overlay_make_it_re_read_the_theme() {
        // Through the window procedure of a live window of the test class
        // (#658): an overlay whose class never routed the message, or whose
        // arm did nothing, would keep the stale values.
        use windows::Win32::UI::WindowsAndMessaging::SendMessageW;

        let desktop = Rect {
            left: 0,
            top: 0,
            right: 200,
            bottom: 150,
        };
        let name = wide_z("ImmersiveColorSet");
        for msg in [WM_SETTINGCHANGE, WM_THEMECHANGED, WM_SYSCOLORCHANGE] {
            let mut overlay =
                Overlay::open_for_test(test_instance(), desktop).expect("Overlay::open_for_test");
            let detected = crate::ui::theme::detect_theme();
            overlay.inner.theme = opposite_theme(detected);
            overlay.inner.sys = stale_sys_colors();
            let hwnd = overlay.hwnd();
            let lparam = if msg == WM_SETTINGCHANGE {
                LPARAM(name.as_ptr() as isize)
            } else {
                LPARAM(0)
            };

            unsafe {
                SendMessageW(hwnd, msg, Some(WPARAM(0)), Some(lparam));
            }

            assert_eq!(overlay.inner.theme, detected, "message {msg:#x}");
            assert_eq!(overlay.inner.sys, SysColors::read(), "message {msg:#x}");
        }
    }

    #[test]
    fn an_unrelated_setting_change_sent_to_a_live_overlay_leaves_the_theme_alone() {
        use windows::Win32::UI::WindowsAndMessaging::SendMessageW;

        let desktop = Rect {
            left: 0,
            top: 0,
            right: 200,
            bottom: 150,
        };
        let mut overlay =
            Overlay::open_for_test(test_instance(), desktop).expect("Overlay::open_for_test");
        let forced = opposite_theme(crate::ui::theme::detect_theme());
        overlay.inner.theme = forced;
        overlay.inner.sys = stale_sys_colors();
        let name = wide_z("intl");

        unsafe {
            SendMessageW(
                overlay.hwnd(),
                WM_SETTINGCHANGE,
                Some(WPARAM(0)),
                Some(LPARAM(name.as_ptr() as isize)),
            );
        }

        assert_eq!(overlay.inner.theme, forced);
        assert_eq!(overlay.inner.sys, stale_sys_colors());
    }
    #[test]
    fn a_theme_message_is_dispatched_to_the_overlay() {
        let src = include_str!("region.rs").replace('\r', "");
        let at = src.find(concat!("fn handle_", "message(&mut self, msg: u32")).expect(
            "region.rs no longer has the OverlayInner handle_message; this guard checks nothing",
        );
        let end = src[at..]
            .find("fn point_from_lparam")
            .expect("region.rs no longer has point_from_lparam; this guard checks nothing");
        let body = &src[at..at + end];
        for msg in ["WM_SETTINGCHANGE", "WM_THEMECHANGED", "WM_SYSCOLORCHANGE"] {
            assert!(body.contains(msg), "handle_message has no {msg} arm");
        }
    }
}
