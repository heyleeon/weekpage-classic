//! macOS NSPanel conversion and window level (see architecture §4).
//!
//! Tauri creates the main window as a plain NSWindow. At setup we swap its class in place
//! (`object_setClass`) to a NSPanel subclass with no ivars, then turn it into a non-activating
//! floating panel: it can become key (we need typing) but never main, showing it does not
//! activate the app (the previous app stays active), it joins every Space and floats over
//! full-screen apps (`FullScreenAuxiliary`; without it the level alone silently does nothing).
//! Show = `makeKeyAndOrderFront`, hide = `orderOut`, always on the main thread.

use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use objc2::runtime::AnyObject;
use objc2::{ClassType, MainThreadOnly, define_class, msg_send};
use objc2_app_kit::{
    NSEvent, NSFloatingWindowLevel, NSPanel, NSWindowCollectionBehavior, NSWindowStyleMask,
    NSWorkspace,
};
use tauri::{Runtime, WebviewWindow};

use crate::error::AppError;

/// When the last window drag started (a click on a drag region counts, moved or not).
static LAST_DRAG: Mutex<Option<Instant>> = Mutex::new(None);

define_class!(
    #[unsafe(super(NSPanel))]
    #[thread_kind = MainThreadOnly]
    #[name = "WeekPagePanel"]
    struct WeekPagePanel;

    impl WeekPagePanel {
        #[unsafe(method(canBecomeKeyWindow))]
        fn can_become_key_window(&self) -> bool {
            true
        }

        #[unsafe(method(canBecomeMainWindow))]
        fn can_become_main_window(&self) -> bool {
            false
        }

        /// Every window drag goes through here (`start_dragging` ends in this call).
        #[unsafe(method(performWindowDragWithEvent:))]
        fn perform_window_drag(&self, event: &NSEvent) {
            *LAST_DRAG.lock().unwrap_or_else(PoisonError::into_inner) = Some(Instant::now());
            // SAFETY: same selector and argument as the overridden method.
            let _: () = unsafe { msg_send![super(self), performWindowDragWithEvent: event] };
        }
    }
);

/// The window's NSWindow viewed as a NSPanel. Only call on the main thread, after `convert`.
fn panel_of<R: Runtime>(window: &WebviewWindow<R>) -> Option<&'static NSPanel> {
    let ptr = window.ns_window().ok()?;
    if ptr.is_null() {
        return None;
    }
    // SAFETY: the pointer is the live NSWindow owned by tao; the main window is never destroyed
    // while the app runs, and after `convert` its class is a NSPanel subclass.
    Some(unsafe { &*(ptr as *const NSPanel) })
}

/// Swaps the class and applies the panel flags. Must run on the main thread (setup does).
pub fn convert<R: Runtime>(window: &WebviewWindow<R>) -> Result<(), AppError> {
    let ptr = window.ns_window()?;
    if ptr.is_null() {
        return Err(AppError::platform("main window has no NSWindow"));
    }
    // SAFETY: WeekPagePanel adds no ivars. The object was allocated for its old class, so the new
    // class must not be larger; it may be smaller. It is on macOS 27: tao's window class has one
    // ivar more than NSWindow, and NSPanel is no longer bigger than NSWindow (528 vs 536 bytes).
    // `AnyObject::set_class` insists on equal sizes and aborts debug builds there, so call the
    // runtime directly after checking the condition that matters.
    unsafe {
        let obj = ptr as *mut AnyObject;
        let new_class = WeekPagePanel::class();
        let old_size = (*obj).class().instance_size();
        let new_size = new_class.instance_size();
        if new_size > old_size {
            return Err(AppError::platform(format!(
                "panel class ({new_size} bytes) does not fit the window ({old_size} bytes)"
            )));
        }
        objc2::ffi::object_setClass(obj, new_class);
    }
    let panel = panel_of(window).ok_or_else(|| AppError::platform("panel conversion failed"))?;
    panel.setStyleMask(panel.styleMask() | NSWindowStyleMask::NonactivatingPanel);
    panel.setFloatingPanel(true);
    panel.setBecomesKeyOnlyIfNeeded(false);
    panel.setHidesOnDeactivate(false);
    panel.setWorksWhenModal(true);
    // NSFloatingWindowLevel is enough to cover full-screen apps (docs/memory/lessons.md, the
    // entry on the non-activating panel over full-screen apps). Do not raise it to
    // NSStatusWindowLevel without checking that IME candidate windows stay above the panel.
    panel.setLevel(NSFloatingWindowLevel);
    panel.setCollectionBehavior(
        NSWindowCollectionBehavior::CanJoinAllSpaces
            | NSWindowCollectionBehavior::FullScreenAuxiliary
            | NSWindowCollectionBehavior::IgnoresCycle,
    );
    log::info!("main window converted to a non-activating NSPanel (floating level)");
    Ok(())
}

/// `makeKeyAndOrderFront` on the main thread.
pub fn show<R: Runtime>(window: &WebviewWindow<R>) -> Result<(), AppError> {
    let w = window.clone();
    window.run_on_main_thread(move || match panel_of(&w) {
        Some(panel) => panel.makeKeyAndOrderFront(None),
        None => {
            let _ = w.show();
            let _ = w.set_focus();
        }
    })?;
    Ok(())
}

/// `orderOut` on the main thread.
pub fn hide<R: Runtime>(window: &WebviewWindow<R>) -> Result<(), AppError> {
    let w = window.clone();
    window.run_on_main_thread(move || match panel_of(&w) {
        Some(panel) => panel.orderOut(None),
        None => {
            let _ = w.hide();
        }
    })?;
    Ok(())
}

/// True when the user turned on "Reduce transparency" (the frontend then paints a solid ring).
pub fn reduce_transparency() -> bool {
    NSWorkspace::sharedWorkspace().accessibilityDisplayShouldReduceTransparency()
}

/// True while any mouse button is down, wherever the pointer is.
pub fn mouse_pressed() -> bool {
    NSEvent::pressedMouseButtons() != 0
}

/// True for two seconds after a window drag started. The move events of a short, quick drag
/// arrive only about half a second after the mouse is released, so the button alone misses it.
pub fn drag_just_started() -> bool {
    LAST_DRAG
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .is_some_and(|at| at.elapsed() < Duration::from_secs(2))
}
