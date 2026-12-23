//! Main window show / hide / focus behaviour (architecture §4).
//!
//! Pure parts (unit tested): which monitor the cursor is on ([`pick_monitor`]), where the window
//! goes on it ([`place`], [`restore`]), where a drag left it ([`dropped`]), what the toggle shortcut does ([`toggle_action`]) and whether a focus
//! loss hides the window ([`blur_hides`]).

use std::collections::BTreeMap;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use tauri::{
    AppHandle, LogicalPosition, LogicalSize, Manager, PhysicalPosition, Position, Runtime,
    WebviewWindow, Window, WindowEvent,
};

use super::{ShellState, lock};
use crate::AppState;
use crate::db::settings;
use crate::error::AppError;
use crate::model::{HiddenPayload, ShownPayload, ShownReason};
use crate::platform;

pub const MAIN_LABEL: &str = "main";

/// Default window size (logical points) and the "work area too small" ratio (ui-spec §1.1).
pub const DEFAULT_SIZE: (f64, f64) = (1280.0, 860.0);
pub const MIN_SIZE: (f64, f64) = (1100.0, 680.0);
pub const SMALL_SCREEN_RATIO: f64 = 0.92;
/// Focus loss is re-checked after this long (Windows focus events are noisy, architecture §4).
pub const BLUR_DEBOUNCE_MS: u64 = 150;
/// A focus loss this soon after a show is ignored.
pub const SHOW_GRACE_MS: u64 = 300;
/// Dropping the window this close to the centre (logical points, both axes) snaps it to the
/// centre and forgets the remembered position of that screen.
pub const CENTRE_SNAP: f64 = 24.0;
/// How often a running window drag is checked for its end.
const DRAG_POLL_MS: u64 = 40;

pub fn main_window<R: Runtime>(app: &AppHandle<R>) -> Result<WebviewWindow<R>, AppError> {
    app.get_webview_window(MAIN_LABEL)
        .ok_or_else(|| AppError::platform("main window not found"))
}

// ── Pure: monitor choice and placement ───────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rect {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

impl Rect {
    fn contains(&self, px: f64, py: f64) -> bool {
        px >= self.x && px < self.x + self.w && py >= self.y && py < self.y + self.h
    }

    fn scaled(&self, by: f64) -> Rect {
        Rect {
            x: self.x / by,
            y: self.y / by,
            w: self.w / by,
            h: self.h / by,
        }
    }
}

/// One monitor as Tauri reports it: frame and work area in "physical" units, plus its scale.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MonitorInfo {
    pub frame: Rect,
    pub work: Rect,
    pub scale: f64,
}

/// Index of the monitor under the cursor; falls back to the primary monitor (then the first one)
/// when the cursor is unknown or outside every monitor. `logical_desktop`: see
/// `platform::logical_desktop` (macOS compares in points, Windows in physical pixels).
pub fn pick_monitor(
    cursor: Option<(f64, f64)>,
    primary_scale: f64,
    monitors: &[MonitorInfo],
    primary: Option<usize>,
    logical_desktop: bool,
) -> Option<usize> {
    if let Some((cx, cy)) = cursor {
        let hit = monitors.iter().position(|m| {
            if logical_desktop {
                let s = if primary_scale > 0.0 {
                    primary_scale
                } else {
                    1.0
                };
                m.frame.scaled(m.scale).contains(cx / s, cy / s)
            } else {
                m.frame.contains(cx, cy)
            }
        });
        if hit.is_some() {
            return hit;
        }
    }
    primary
        .filter(|&i| i < monitors.len())
        .or(if monitors.is_empty() { None } else { Some(0) })
}

/// Where the window goes on a monitor.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Placement {
    /// Window size in logical points.
    pub size: (f64, f64),
    /// Top-left of the work area (to move onto the screen before resizing), desktop units.
    pub anchor: (f64, f64),
    /// Final top-left, centred in the work area, desktop units.
    pub position: (f64, f64),
}

fn fit(default: f64, min: f64, available: f64) -> f64 {
    if available >= default {
        default
    } else {
        (available * SMALL_SCREEN_RATIO)
            .max(min.min(available))
            .floor()
    }
}

/// Default size (92 % of the work area when it is smaller), centred in the work area.
/// Desktop units are logical points when `logical_desktop`, physical pixels otherwise.
pub fn place(m: &MonitorInfo, logical_desktop: bool) -> Placement {
    let scale = if m.scale > 0.0 { m.scale } else { 1.0 };
    let work_l = m.work.scaled(scale);
    let w = fit(DEFAULT_SIZE.0, MIN_SIZE.0, work_l.w);
    let h = fit(DEFAULT_SIZE.1, MIN_SIZE.1, work_l.h);
    let (anchor, position) = if logical_desktop {
        (
            (work_l.x, work_l.y),
            (
                (work_l.x + (work_l.w - w) / 2.0).round(),
                (work_l.y + (work_l.h - h) / 2.0).round(),
            ),
        )
    } else {
        (
            (m.work.x, m.work.y),
            (
                (m.work.x + (m.work.w - w * scale) / 2.0).round(),
                (m.work.y + (m.work.h - h * scale) / 2.0).round(),
            ),
        )
    };
    Placement {
        size: (w, h),
        anchor,
        position,
    }
}

// ── Pure: remembered positions ───────────────────────────────────────────────────────────────

/// Where the user left the window, per screen ([`monitor_key`]): the offset of its top-left
/// corner from the screen's top-left corner, in logical points. No entry = centred.
pub type WindowPositions = BTreeMap<String, (i32, i32)>;

/// Desktop units per logical point on a monitor (see `platform::logical_desktop`).
fn units_per_point(m: &MonitorInfo, logical_desktop: bool) -> f64 {
    if logical_desktop || m.scale <= 0.0 {
        1.0
    } else {
        m.scale
    }
}

/// A monitor's rectangle in desktop units.
fn in_desktop(m: &MonitorInfo, r: Rect, logical_desktop: bool) -> Rect {
    if logical_desktop && m.scale > 0.0 {
        r.scaled(m.scale)
    } else {
        r
    }
}

/// Names a screen: the model name plus its place in the arrangement, because two screens of the
/// same model report the same name.
pub fn monitor_key(name: Option<&str>, m: &MonitorInfo, logical_desktop: bool) -> String {
    let f = in_desktop(m, m.frame, logical_desktop);
    format!("{}@{:.0},{:.0}", name.unwrap_or("?"), f.x, f.y)
}

/// Top-left that centres a window of `size` (logical points) in the work area, desktop units.
fn centred(m: &MonitorInfo, size: (f64, f64), logical_desktop: bool) -> (f64, f64) {
    let u = units_per_point(m, logical_desktop);
    let work = in_desktop(m, m.work, logical_desktop);
    (
        (work.x + (work.w - size.0 * u) / 2.0).round(),
        (work.y + (work.h - size.1 * u) / 2.0).round(),
    )
}

/// Moves a placement to the remembered `offset`, kept entirely inside the work area (the screen
/// may have become smaller since).
pub fn restore(
    p: Placement,
    m: &MonitorInfo,
    offset: (i32, i32),
    logical_desktop: bool,
) -> Placement {
    let u = units_per_point(m, logical_desktop);
    let frame = in_desktop(m, m.frame, logical_desktop);
    let work = in_desktop(m, m.work, logical_desktop);
    let keep = |v: f64, start: f64, room: f64| v.min(start + room.max(0.0)).max(start).round();
    Placement {
        position: (
            keep(
                frame.x + f64::from(offset.0) * u,
                work.x,
                work.w - p.size.0 * u,
            ),
            keep(
                frame.y + f64::from(offset.1) * u,
                work.y,
                work.h - p.size.1 * u,
            ),
        ),
        ..p
    }
}

/// Where a drag left the window.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Dropped {
    /// Close enough to the centre: snap to this position (desktop units), remember nothing.
    Centre((f64, f64)),
    /// Remember this offset (see [`WindowPositions`]).
    At((i32, i32)),
}

/// `position` (desktop units) and `size` (logical points) of the window when it was let go.
pub fn dropped(
    m: &MonitorInfo,
    position: (f64, f64),
    size: (f64, f64),
    logical_desktop: bool,
) -> Dropped {
    let u = units_per_point(m, logical_desktop);
    let centre = centred(m, size, logical_desktop);
    let snap = CENTRE_SNAP * u;
    if (position.0 - centre.0).abs() <= snap && (position.1 - centre.1).abs() <= snap {
        return Dropped::Centre(centre);
    }
    let frame = in_desktop(m, m.frame, logical_desktop);
    Dropped::At((
        ((position.0 - frame.x) / u).round() as i32,
        ((position.1 - frame.y) / u).round() as i32,
    ))
}

// ── Pure: toggle and blur ────────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToggleAction {
    Show,
    Hide,
    Focus,
}

/// Hidden → show; visible and focused → hide; visible but not focused (pinned) → focus.
pub fn toggle_action(visible: bool, focused: bool) -> ToggleAction {
    match (visible, focused) {
        (false, _) => ToggleAction::Show,
        (true, true) => ToggleAction::Hide,
        (true, false) => ToggleAction::Focus,
    }
}

/// Everything the debounced blur check looks at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BlurCheck {
    /// `settings.hideOnBlur` (false = pinned).
    pub hide_on_blur: bool,
    /// Blur guard reference count.
    pub guard: i32,
    /// Milliseconds between the last show and the focus loss (None = never shown).
    pub ms_since_shown_at_blur: Option<u64>,
    /// No focus change happened during the debounce wait.
    pub still_current: bool,
    /// Window state after the debounce wait.
    pub visible: bool,
    pub focused: bool,
}

/// True when a focus loss should hide the window (after the 150 ms debounce).
pub fn blur_hides(c: &BlurCheck) -> bool {
    c.hide_on_blur
        && c.guard <= 0
        && c.still_current
        && c.visible
        && !c.focused
        && c.ms_since_shown_at_blur
            .is_none_or(|ms| ms >= SHOW_GRACE_MS)
}

// ── Effects ──────────────────────────────────────────────────────────────────────────────────

fn monitor_info(m: &tauri::Monitor) -> MonitorInfo {
    let pos = m.position();
    let size = m.size();
    let work = m.work_area();
    MonitorInfo {
        frame: Rect {
            x: f64::from(pos.x),
            y: f64::from(pos.y),
            w: f64::from(size.width),
            h: f64::from(size.height),
        },
        work: Rect {
            x: f64::from(work.position.x),
            y: f64::from(work.position.y),
            w: f64::from(work.size.width),
            h: f64::from(work.size.height),
        },
        scale: m.scale_factor(),
    }
}

fn desktop_position(logical: bool, (x, y): (f64, f64)) -> Position {
    if logical {
        Position::Logical(LogicalPosition::new(x, y))
    } else {
        Position::Physical(PhysicalPosition::new(x.round() as i32, y.round() as i32))
    }
}

/// Moves the window onto the cursor's monitor, sizes it there and puts it where the user last left
/// it on that monitor (centred in the work area when it was never dragged there).
fn position_on_cursor_monitor<R: Runtime>(app: &AppHandle<R>, window: &WebviewWindow<R>) {
    let monitors = match app.available_monitors() {
        Ok(m) if !m.is_empty() => m,
        Ok(_) => {
            log::warn!("show: no monitors reported, keeping the current position");
            return;
        }
        Err(e) => {
            log::warn!("show: listing monitors failed ({e}), keeping the current position");
            return;
        }
    };
    let infos: Vec<MonitorInfo> = monitors.iter().map(monitor_info).collect();
    let primary = app.primary_monitor().ok().flatten();
    let primary_scale = primary.as_ref().map_or(1.0, |p| p.scale_factor());
    let primary_index = primary.as_ref().and_then(|p| {
        let pi = monitor_info(p);
        infos.iter().position(|m| m.frame == pi.frame)
    });
    let cursor = app.cursor_position().ok().map(|p| (p.x, p.y));
    let logical = platform::logical_desktop();
    let Some(index) = pick_monitor(cursor, primary_scale, &infos, primary_index, logical) else {
        log::warn!("show: no monitor found, keeping the current position");
        return;
    };
    if cursor.is_none_or(|(x, y)| {
        pick_monitor(Some((x, y)), primary_scale, &infos, None, logical).is_none()
    }) {
        log::warn!("show: cursor is not on any monitor, falling back to the primary monitor");
    }
    let mut p = place(&infos[index], logical);
    let key = monitor_key(
        monitors[index].name().map(String::as_str),
        &infos[index],
        logical,
    );
    if let Some(offset) = read_positions(app).get(&key) {
        p = restore(p, &infos[index], *offset, logical);
    }
    // Move first, then size (mixed scale factors: sizing on the old screen would jump).
    let _ = window.set_position(desktop_position(logical, p.anchor));
    let _ = window.set_size(LogicalSize::new(p.size.0, p.size.1));
    let _ = window.set_position(desktop_position(logical, p.position));
    log::debug!(
        "show: monitor {index} scale {} -> size {:?} at {:?}",
        infos[index].scale,
        p.size,
        p.position
    );
}

/// Remembered positions: a `cache:*` entry of this computer's settings table.
const POSITIONS_KEY: &str = "cache:window-positions";

fn read_positions<R: Runtime>(app: &AppHandle<R>) -> WindowPositions {
    let Some(state) = app.try_state::<AppState>() else {
        return WindowPositions::new();
    };
    match state
        .db
        .with_conn(|c| settings::get_cache(c, POSITIONS_KEY))
    {
        Ok(Some(json)) => serde_json::from_str(&json).unwrap_or_else(|e| {
            log::warn!("window positions unreadable ({e}), centring");
            WindowPositions::new()
        }),
        Ok(None) => WindowPositions::new(),
        Err(e) => {
            log::warn!("reading window positions failed ({e}), centring");
            WindowPositions::new()
        }
    }
}

fn write_positions<R: Runtime>(
    app: &AppHandle<R>,
    positions: &WindowPositions,
) -> Result<(), AppError> {
    let Some(state) = app.try_state::<AppState>() else {
        return Ok(());
    };
    let json = serde_json::to_string(positions)
        .map_err(|e| AppError::platform(format!("window positions: {e}")))?;
    let now = state.clock.now_ms();
    state
        .db
        .with_conn(|c| settings::set_cache(c, POSITIONS_KEY, &json, now))
}

/// The window moved. If that was the user dragging it, wait for the release, then remember the
/// place ([`finish_drag`]) and take the focus back in case it went elsewhere during the drag:
/// a window must not vanish the moment it is put down. Until then `dragging` keeps a focus loss from hiding the window.
fn on_moved<R: Runtime>(app: &AppHandle<R>) {
    let Some(s) = app.try_state::<ShellState>() else {
        return;
    };
    if !platform::user_drags_window() || s.dragging.swap(true, Ordering::SeqCst) {
        return;
    }
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        while platform::mouse_pressed() {
            tokio::time::sleep(Duration::from_millis(DRAG_POLL_MS)).await;
        }
        // Let the last move land before reading the position back.
        tokio::time::sleep(Duration::from_millis(DRAG_POLL_MS)).await;
        if let Err(e) = finish_drag(&app) {
            log::warn!("window drag: remembering the position failed: {e}");
        }
        if let Err(e) = refocus(&app) {
            log::warn!("window drag: taking the focus back failed: {e}");
        }
        if let Some(s) = app.try_state::<ShellState>() {
            s.dragging.store(false, Ordering::SeqCst);
        }
    });
}

/// Focuses the window again if it is visible and lost the focus.
fn refocus<R: Runtime>(app: &AppHandle<R>) -> Result<(), AppError> {
    let window = main_window(app)?;
    if window.is_visible()? && !window.is_focused()? {
        platform::show_panel(&window)?;
    }
    Ok(())
}

/// Remembers where the window was dropped, or snaps it to the centre (see [`dropped`]).
fn finish_drag<R: Runtime>(app: &AppHandle<R>) -> Result<(), AppError> {
    let window = main_window(app)?;
    let logical = platform::logical_desktop();
    let scale = window.scale_factor()?.max(f64::MIN_POSITIVE);
    let (pos, size) = (window.outer_position()?, window.outer_size()?);
    let size = (
        f64::from(size.width) / scale,
        f64::from(size.height) / scale,
    );
    let units = if logical { scale } else { 1.0 };
    let position = (f64::from(pos.x) / units, f64::from(pos.y) / units);
    let middle = (
        position.0 + size.0 * scale / units / 2.0,
        position.1 + size.1 * scale / units / 2.0,
    );
    let monitors = app.available_monitors()?;
    let infos: Vec<MonitorInfo> = monitors.iter().map(monitor_info).collect();
    // `middle` is in desktop units already, hence the primary scale of 1.
    let Some(index) = pick_monitor(Some(middle), 1.0, &infos, None, logical) else {
        return Ok(());
    };
    let key = monitor_key(
        monitors[index].name().map(String::as_str),
        &infos[index],
        logical,
    );
    let mut positions = read_positions(app);
    let mut ours = place(&infos[index], logical);
    if let Some(offset) = positions.get(&key) {
        ours = restore(ours, &infos[index], *offset, logical);
    }
    if (position.0 - ours.position.0).abs() < 1.0 && (position.1 - ours.position.1).abs() < 1.0 {
        // Where `show_main` puts it anyway (e.g. summoned by a click on the tray icon).
        return Ok(());
    }
    let outcome = dropped(&infos[index], position, size, logical);
    log::info!("window dragged on {key}: {outcome:?}");
    match outcome {
        Dropped::Centre(centre) => {
            window.set_position(desktop_position(logical, centre))?;
            if positions.remove(&key).is_none() {
                return Ok(());
            }
        }
        Dropped::At(offset) => {
            positions.insert(key, offset);
        }
    }
    write_positions(app, &positions)
}

/// Shows and focuses the main window on the cursor's monitor, then emits `shell://shown`.
/// Before the first frame the request is remembered and served by `window_ready`.
pub fn show_main<R: Runtime>(app: &AppHandle<R>, reason: ShownReason) -> Result<(), AppError> {
    if let Some(s) = app.try_state::<ShellState>()
        && !s.ready.load(Ordering::SeqCst)
    {
        *lock(&s.pending_show) = Some(reason);
        log::info!("show ({reason:?}) requested before the first frame: deferred");
        return Ok(());
    }
    let window = main_window(app)?;
    position_on_cursor_monitor(app, &window);
    platform::show_panel(&window)?;
    if let Some(s) = app.try_state::<ShellState>() {
        *lock(&s.shown_at) = Some(Instant::now());
        s.focus_seq.fetch_add(1, Ordering::SeqCst);
    }
    log::info!("main window shown ({reason:?})");
    super::emit(app, ShownPayload { reason });
    super::shortcut::refresh_conflict(app);
    Ok(())
}

/// Command `window_ready`: the first frame is rendered. Shows the window unless launched by the
/// login item (`--autostart`); a show requested earlier wins over that.
pub fn ready<R: Runtime>(app: &AppHandle<R>) -> Result<(), AppError> {
    let Some(s) = app.try_state::<ShellState>() else {
        return show_main(app, ShownReason::Launch);
    };
    if s.ready.swap(true, Ordering::SeqCst) {
        log::debug!("window_ready again (webview reload): ignored");
        return Ok(());
    }
    let pending = lock(&s.pending_show).take();
    match pending {
        Some(reason) => show_main(app, reason),
        None if s.autostart_launch => {
            log::info!("first frame ready; autostart launch stays hidden");
            Ok(())
        }
        None => show_main(app, ShownReason::Launch),
    }
}

/// Command `window_hide`: last Esc layer, Cmd+W; also tray / shortcut toggles and blur. Emits
/// `shell://hidden` (the page resets while nobody sees it), then refreshes the tray's overdue dot
/// (a step ticked or dated just before hiding shows at once).
pub fn hide<R: Runtime>(app: &AppHandle<R>) -> Result<(), AppError> {
    platform::hide_panel(&main_window(app)?)?;
    super::emit(app, HiddenPayload {});
    super::tray::refresh_badge_soon(app);
    Ok(())
}

/// The global shortcut / tray left click: show, hide or focus (see [`toggle_action`]).
pub fn toggle<R: Runtime>(app: &AppHandle<R>, reason: ShownReason) -> Result<(), AppError> {
    let window = main_window(app)?;
    let visible = window.is_visible().unwrap_or(false);
    let focused = window.is_focused().unwrap_or(false);
    match toggle_action(visible, focused) {
        ToggleAction::Show => show_main(app, reason),
        ToggleAction::Hide => {
            log::info!("toggle: hiding the main window");
            hide(app)
        }
        ToggleAction::Focus => {
            log::info!("toggle: focusing the visible main window");
            platform::show_panel(&window)
        }
    }
}

/// Command `set_blur_guard`: reference-counted "do not hide on blur".
pub fn set_blur_guard<R: Runtime>(app: &AppHandle<R>, active: bool) -> Result<(), AppError> {
    let Some(s) = app.try_state::<ShellState>() else {
        return Ok(());
    };
    let now = if active {
        s.blur_guard.fetch_add(1, Ordering::SeqCst) + 1
    } else {
        let prev = s
            .blur_guard
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |v| Some((v - 1).max(0)))
            .unwrap_or(0);
        (prev - 1).max(0)
    };
    log::debug!("blur guard {} -> {now}", if active { "up" } else { "down" });
    Ok(())
}

/// Window events: debounced hide on blur, CloseRequested → hide, Moved → remember a user drag.
pub fn on_window_event<R: Runtime>(window: &Window<R>, event: &WindowEvent) {
    if window.label() != MAIN_LABEL {
        return;
    }
    let app = window.app_handle();
    match event {
        WindowEvent::CloseRequested { api, .. } => {
            api.prevent_close();
            if let Err(e) = hide(app) {
                log::warn!("close request: hide failed: {e}");
            }
        }
        WindowEvent::Focused(true) => {
            if let Some(s) = app.try_state::<ShellState>() {
                s.focus_seq.fetch_add(1, Ordering::SeqCst);
            }
        }
        WindowEvent::Focused(false) => schedule_blur_check(app),
        WindowEvent::Moved(_) => on_moved(app),
        _ => {}
    }
}

fn schedule_blur_check<R: Runtime>(app: &AppHandle<R>) {
    let Some(s) = app.try_state::<ShellState>() else {
        return;
    };
    let seq = s.focus_seq.fetch_add(1, Ordering::SeqCst) + 1;
    let since_shown = s.ms_since_shown();
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(Duration::from_millis(BLUR_DEBOUNCE_MS)).await;
        let Some(s) = app.try_state::<ShellState>() else {
            return;
        };
        // Never hide the window out from under the mouse: decide once the drag is over.
        while s.dragging.load(Ordering::SeqCst) {
            tokio::time::sleep(Duration::from_millis(DRAG_POLL_MS)).await;
        }
        let Ok(window) = main_window(&app) else {
            return;
        };
        let check = BlurCheck {
            hide_on_blur: s.hide_on_blur.load(Ordering::SeqCst),
            guard: s.blur_guard.load(Ordering::SeqCst),
            ms_since_shown_at_blur: since_shown,
            still_current: s.focus_seq.load(Ordering::SeqCst) == seq,
            visible: window.is_visible().unwrap_or(false),
            focused: window.is_focused().unwrap_or(true),
        };
        if blur_hides(&check) {
            log::info!("focus lost: hiding the main window");
            if let Err(e) = hide(&app) {
                log::warn!("blur hide failed: {e}");
            }
        } else {
            log::debug!("focus lost, kept visible: {check:?}");
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mon(x: f64, y: f64, w: f64, h: f64, menu: f64, scale: f64) -> MonitorInfo {
        MonitorInfo {
            frame: Rect { x, y, w, h },
            work: Rect {
                x,
                y: y + menu,
                w,
                h: h - menu,
            },
            scale,
        }
    }

    /// macOS: Retina built-in (2x, 1512×982 pt) as primary at the origin, a 1x 1920×1080 screen
    /// to its right. tao: monitor "physical" = points × own scale, cursor = points × primary scale.
    fn mac_pair() -> Vec<MonitorInfo> {
        vec![
            // Secondary first so a naive physical test would pick it by mistake.
            mon(1512.0, 0.0, 1920.0, 1080.0, 25.0, 1.0),
            mon(0.0, 0.0, 3024.0, 1964.0, 74.0, 2.0),
        ]
    }

    #[test]
    fn mac_mixed_scale_picks_the_screen_under_the_cursor() {
        let mons = mac_pair();
        // Cursor at (1000, 100) pt on the Retina screen → physical (2000, 200) by primary scale.
        assert_eq!(
            pick_monitor(Some((2000.0, 200.0)), 2.0, &mons, Some(1), true),
            Some(1)
        );
        // The naive physical test would have matched the secondary (1512..3432).
        assert_eq!(
            pick_monitor(Some((2000.0, 200.0)), 2.0, &mons, Some(1), false),
            Some(0)
        );
        // Cursor at (2000, 500) pt on the 1x screen → physical (4000, 1000).
        assert_eq!(
            pick_monitor(Some((4000.0, 1000.0)), 2.0, &mons, Some(1), true),
            Some(0)
        );
    }

    #[test]
    fn windows_mixed_scale_uses_physical_pixels() {
        let mons = vec![
            mon(0.0, 0.0, 1920.0, 1080.0, 0.0, 1.0),
            mon(1920.0, 0.0, 3840.0, 2160.0, 0.0, 1.5),
        ];
        assert_eq!(
            pick_monitor(Some((2500.0, 300.0)), 1.0, &mons, Some(0), false),
            Some(1)
        );
        assert_eq!(
            pick_monitor(Some((100.0, 100.0)), 1.0, &mons, Some(0), false),
            Some(0)
        );
    }

    #[test]
    fn cursor_outside_every_monitor_falls_back_to_primary() {
        let mons = mac_pair();
        assert_eq!(
            pick_monitor(Some((-500.0, -500.0)), 2.0, &mons, Some(1), true),
            Some(1)
        );
        assert_eq!(pick_monitor(None, 2.0, &mons, Some(1), true), Some(1));
        assert_eq!(pick_monitor(None, 2.0, &mons, None, true), Some(0));
        assert_eq!(pick_monitor(None, 1.0, &[], None, false), None);
    }

    #[test]
    fn placement_centres_in_logical_points_on_mac() {
        let mons = mac_pair();
        // Retina: work area 1512×945 pt starting at y=37 pt (74 px / 2).
        let p = place(&mons[1], true);
        assert_eq!(p.size, (1280.0, 860.0));
        assert_eq!(p.anchor, (0.0, 37.0));
        assert_eq!(p.position, (116.0, 80.0)); // (1512-1280)/2, 37 + (945-860)/2 = 79.5 → 80
        // 1x screen to the right: x offset 1512 pt.
        let q = place(&mons[0], true);
        assert_eq!(q.position, (1832.0, 123.0)); // 1512 + 320, 25 + (1055-860)/2 = 122.5 → 123
    }

    #[test]
    fn placement_centres_in_physical_pixels_on_windows() {
        let m = MonitorInfo {
            frame: Rect {
                x: 1920.0,
                y: 0.0,
                w: 3840.0,
                h: 2160.0,
            },
            work: Rect {
                x: 1920.0,
                y: 0.0,
                w: 3840.0,
                h: 2112.0,
            },
            scale: 1.5,
        };
        let p = place(&m, false);
        assert_eq!(p.size, (1280.0, 860.0));
        assert_eq!(p.anchor, (1920.0, 0.0));
        assert_eq!(p.position, (2880.0, 411.0)); // 1920 + (3840-1920)/2, (2112-1290)/2
    }

    #[test]
    fn small_work_area_uses_92_percent() {
        // 1366×768 laptop at 1x with a 40 px taskbar: work area 1366×728.
        let m = mon(0.0, 0.0, 1366.0, 768.0, 40.0, 1.0);
        let p = place(&m, false);
        assert_eq!(p.size, (1280.0, 680.0)); // width fits; 728 × 0.92 = 669.8 < min 680 → 680
        let tiny = mon(0.0, 0.0, 1000.0, 600.0, 0.0, 1.0);
        let q = place(&tiny, false);
        assert_eq!(q.size, (1000.0, 600.0)); // smaller than the minimum: whole work area
        let mid = mon(0.0, 0.0, 1250.0, 840.0, 0.0, 1.0);
        assert_eq!(place(&mid, false).size, (1150.0, 772.0)); // 92 %
    }

    #[test]
    fn remembered_position_round_trips() {
        for (m, logical) in [
            (mac_pair()[0], true),
            (mac_pair()[1], true),
            (mon(1920.0, 0.0, 3840.0, 2160.0, 48.0, 1.5), false),
        ] {
            let p = place(&m, logical);
            let moved = (p.position.0 - 60.0, p.position.1 + 30.0);
            let Dropped::At(offset) = dropped(&m, moved, p.size, logical) else {
                panic!("60 units off centre must be remembered");
            };
            let r = restore(p, &m, offset, logical);
            // Offsets are whole points: at 1.5x that is within one physical pixel.
            assert!((r.position.0 - moved.0).abs() <= 1.0, "{r:?} {moved:?}");
            assert!((r.position.1 - moved.1).abs() <= 1.0, "{r:?} {moved:?}");
            assert_eq!((r.size, r.anchor), (p.size, p.anchor));
        }
    }

    #[test]
    fn dropping_near_the_centre_snaps() {
        let m = mac_pair()[1];
        let p = place(&m, true);
        let (x, y) = p.position;
        assert_eq!(
            dropped(&m, (x + 24.0, y - 24.0), p.size, true),
            Dropped::Centre((x, y))
        );
        // Both axes have to be close; offsets count from the frame, not the work area.
        assert_eq!(
            dropped(&m, (x, y + 25.0), p.size, true),
            Dropped::At((116, 105))
        );
        // 24 points are 36 physical pixels at 1.5x.
        let w = mon(0.0, 0.0, 3840.0, 2160.0, 48.0, 1.5);
        let q = place(&w, false);
        let at = (q.position.0 + 36.0, q.position.1);
        assert_eq!(dropped(&w, at, q.size, false), Dropped::Centre(q.position));
    }

    #[test]
    fn remembered_position_is_kept_inside_the_work_area() {
        let m = mac_pair()[1]; // work area 1512×945 pt at (0, 37), window 1280×860
        let p = place(&m, true);
        assert_eq!(restore(p, &m, (5000, 5000), true).position, (232.0, 122.0));
        assert_eq!(restore(p, &m, (-300, 0), true).position, (0.0, 37.0));
        // Second screen: clamped to that screen, not to the desktop origin.
        let right = mac_pair()[0];
        let q = place(&right, true);
        assert_eq!(restore(q, &right, (-1, -1), true).position, (1512.0, 25.0));
        // A screen smaller than the minimum size: the window fills it from its corner.
        let tiny = mon(0.0, 0.0, 1000.0, 600.0, 0.0, 1.0);
        let t = place(&tiny, false);
        assert_eq!(restore(t, &tiny, (90, 90), false).position, (0.0, 0.0));
    }

    #[test]
    fn monitor_keys_tell_identical_screens_apart() {
        let a = mon(0.0, 0.0, 5120.0, 2880.0, 60.0, 2.0);
        let b = mon(5120.0, 0.0, 5120.0, 2880.0, 60.0, 2.0);
        assert_eq!(monitor_key(Some("Monitor #1"), &a, true), "Monitor #1@0,0");
        assert_eq!(
            monitor_key(Some("Monitor #1"), &b, true),
            "Monitor #1@2560,0"
        );
        assert_eq!(monitor_key(None, &b, false), "?@5120,0");
    }

    #[test]
    fn toggle_matrix() {
        assert_eq!(toggle_action(false, false), ToggleAction::Show);
        assert_eq!(toggle_action(false, true), ToggleAction::Show);
        assert_eq!(toggle_action(true, true), ToggleAction::Hide);
        assert_eq!(toggle_action(true, false), ToggleAction::Focus);
    }

    fn blur() -> BlurCheck {
        BlurCheck {
            hide_on_blur: true,
            guard: 0,
            ms_since_shown_at_blur: Some(2_000),
            still_current: true,
            visible: true,
            focused: false,
        }
    }

    #[test]
    fn blur_debounce_state_machine() {
        assert!(blur_hides(&blur()));
        assert!(blur_hides(&BlurCheck {
            ms_since_shown_at_blur: None,
            ..blur()
        }));
        // Pinned.
        assert!(!blur_hides(&BlurCheck {
            hide_on_blur: false,
            ..blur()
        }));
        // Blur guard held (drag, dialog, recording).
        assert!(!blur_hides(&BlurCheck { guard: 1, ..blur() }));
        // Within 300 ms of a show.
        assert!(!blur_hides(&BlurCheck {
            ms_since_shown_at_blur: Some(299),
            ..blur()
        }));
        assert!(blur_hides(&BlurCheck {
            ms_since_shown_at_blur: Some(300),
            ..blur()
        }));
        // Focus came back (or another focus change) during the 150 ms wait.
        assert!(!blur_hides(&BlurCheck {
            still_current: false,
            ..blur()
        }));
        assert!(!blur_hides(&BlurCheck {
            focused: true,
            ..blur()
        }));
        // Already hidden.
        assert!(!blur_hides(&BlurCheck {
            visible: false,
            ..blur()
        }));
    }
}
